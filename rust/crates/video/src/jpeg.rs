//! Small JPEG pictures, made by the Windows Imaging Component.

use bytes::Bytes;
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
    GUID_WICPixelFormat32bppBGR, IWICImagingFactory, WICBitmapEncoderNoCache,
    WICBitmapInterpolationModeFant,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPBAG2};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, STREAM_SEEK_SET};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{PWSTR, w};

use crate::error::{Context, Result};
use crate::geometry::Size;

/// `pixels` are BGRA rows without gaps; alpha is ignored. Scales from `from` to `to`.
pub(crate) fn encode(pixels: &[u8], from: Size, to: Size, quality: f32) -> Result<Bytes> {
    encode_(pixels, from, to, quality).context("make a JPEG picture")
}

fn encode_(pixels: &[u8], from: Size, to: Size, quality: f32) -> windows::core::Result<Bytes> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = factory.CreateBitmapFromMemory(
            from.width,
            from.height,
            &GUID_WICPixelFormat32bppBGR,
            from.width * 4,
            pixels,
        )?;
        let scaler = factory.CreateBitmapScaler()?;
        let mode = WICBitmapInterpolationModeFant;
        scaler.Initialize(&bitmap, to.width, to.height, mode)?;

        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let (mut frame, mut options) = (None, None);
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let missing = || windows::Win32::Foundation::E_POINTER;
        let (frame, options) = (frame.ok_or_else(missing)?, options.ok_or_else(missing)?);
        let option = PROPBAG2 {
            // Only read, whatever the type says.
            pstrName: PWSTR(w!("ImageQuality").0.cast_mut()),
            ..Default::default()
        };
        options.Write(1, &option, &VARIANT::from(quality))?;
        frame.Initialize(&options)?;
        frame.SetSize(to.width, to.height)?;
        let mut format = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut format)?;
        // Converts the format as well.
        frame.WriteSource(&scaler, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;

        let mut length = 0;
        stream.Seek(
            0,
            windows::Win32::System::Com::STREAM_SEEK_END,
            Some(&mut length),
        )?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_a_jpeg() {
        crate::mf::start_com().unwrap();
        let from = Size::new(640, 400);
        let pixels: Vec<u8> = (0..from.width * from.height)
            .flat_map(|n| [n as u8, (n >> 8) as u8, 90, 0])
            .collect();
        let to = Size::new(320, 200);
        let picture = encode(&pixels, from, to, 0.75).unwrap();
        assert_eq!(picture[..3], [0xff, 0xd8, 0xff]);
        assert_eq!(picture[picture.len() - 2..], [0xff, 0xd9]);
        assert!(encode(&pixels, from, to, 0.75).unwrap() == picture);
        assert!(encode(&pixels, from, to, 0.2).unwrap().len() < picture.len());
    }
}
