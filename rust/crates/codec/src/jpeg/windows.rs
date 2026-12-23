//! The Windows Imaging Component.

use bytes::Bytes;
use windows::Win32::Foundation::{E_POINTER, HGLOBAL};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
    GUID_WICPixelFormat32bppBGR, IWICImagingFactory, WICBitmapEncoderNoCache,
    WICBitmapInterpolationModeFant,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPBAG2};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, STREAM_SEEK_END, STREAM_SEEK_SET,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{PWSTR, w};

use super::Pixels;
use crate::error::{Context, Result};
use crate::mf::start_com;

/// `to` is not larger than the picture, `quality` goes from 0 to 1.
pub(super) fn encode(pixels: Pixels<'_>, to: (u32, u32), quality: f32) -> Result<Bytes> {
    start_com()?;
    make(pixels, to, quality).context("make a JPEG picture")
}

fn make(pixels: Pixels<'_>, to: (u32, u32), quality: f32) -> windows::core::Result<Bytes> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = factory.CreateBitmapFromMemory(
            pixels.width,
            pixels.height,
            &GUID_WICPixelFormat32bppBGR,
            pixels.stride,
            pixels.data,
        )?;
        let scaler = factory.CreateBitmapScaler()?;
        scaler.Initialize(&bitmap, to.0, to.1, WICBitmapInterpolationModeFant)?;

        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let (mut frame, mut options) = (None, None);
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let frame = frame.ok_or(E_POINTER)?;
        let options = options.ok_or(E_POINTER)?;
        let option = PROPBAG2 {
            // Only read, whatever the type says.
            pstrName: PWSTR(w!("ImageQuality").0.cast_mut()),
            ..Default::default()
        };
        options.Write(1, &option, &VARIANT::from(quality))?;
        frame.Initialize(&options)?;
        frame.SetSize(to.0, to.1)?;
        let mut format = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut format)?;
        // Converts the format as well.
        frame.WriteSource(&scaler, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;

        let mut length = 0;
        stream.Seek(0, STREAM_SEEK_END, Some(&mut length))?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut out = vec![0; length as usize];
        let mut read = 0;
        stream
            .Read(out.as_mut_ptr().cast(), out.len() as u32, Some(&mut read))
            .ok()?;
        out.truncate(read as usize);
        Ok(out.into())
    }
}
