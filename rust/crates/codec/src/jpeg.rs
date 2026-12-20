//! JPEG pictures, scaled and encoded by the Windows Imaging Component.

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

use crate::error::{CodecError, Context, Result};
use crate::mf::start_com;

/// A picture as rows of BGRA, from the top. Alpha is ignored.
#[derive(Debug, Clone, Copy)]
pub struct Pixels<'a> {
    /// At least `stride * (height - 1) + width * 4` bytes.
    pub data: &'a [u8],
    /// In pixels.
    pub width: u32,
    /// In pixels.
    pub height: u32,
    /// Bytes from one row to the next.
    pub stride: u32,
}

impl Pixels<'_> {
    fn is_complete(&self) -> bool {
        let (width, height) = (u64::from(self.width), u64::from(self.height));
        let stride = u64::from(self.stride);
        width > 0
            && height > 0
            && stride >= width * 4
            && self.data.len() as u64 >= stride * (height - 1) + width * 4
    }
}

/// Makes the picture fit into `max`, keeping its shape and never enlarging it. `quality` goes
/// from 0 to 1. Blocks for a few milliseconds.
pub fn jpeg(pixels: Pixels<'_>, max: (u32, u32), quality: f32) -> Result<Bytes> {
    if !pixels.is_complete() {
        return Err(CodecError::Parameters("the picture is incomplete"));
    }
    start_com()?;
    let size = fit((pixels.width, pixels.height), max);
    encode(pixels, size, quality.clamp(0.0, 1.0)).context("make a JPEG picture")
}

fn fit(from: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let ratio = |max: u32, from: u32| f64::from(max) / f64::from(from);
    let scale = ratio(max.0, from.0).min(ratio(max.1, from.1)).min(1.0);
    let side = |from: u32| ((f64::from(from) * scale).round() as u32).max(1);
    (side(from.0), side(from.1))
}

fn encode(pixels: Pixels<'_>, to: (u32, u32), quality: f32) -> windows::core::Result<Bytes> {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Width and height from the frame header.
    fn size(jpeg: &[u8]) -> (u32, u32) {
        let mut at = 2;
        loop {
            let number = |at: usize| u32::from(u16::from_be_bytes([jpeg[at], jpeg[at + 1]]));
            assert_eq!(jpeg[at], 0xff);
            if jpeg[at + 1] == 0xc0 {
                return (number(at + 7), number(at + 5));
            }
            at += 2 + number(at + 2) as usize;
        }
    }

    fn picture(width: u32, height: u32, stride: u32) -> Vec<u8> {
        (0..height * stride)
            .map(|at| match (at % stride) / 4 {
                x if x >= width => 255,
                x => (x * 200 / width) as u8,
            })
            .collect()
    }

    #[test]
    fn keeps_the_shape_and_never_enlarges() {
        assert_eq!(fit((2400, 1600), (320, 320)), (320, 213));
        assert_eq!(fit((1600, 2400), (320, 320)), (213, 320));
        assert_eq!(fit((100, 50), (320, 320)), (100, 50));
        assert_eq!(fit((5000, 1), (100, 100)), (100, 1));
    }

    #[test]
    fn makes_a_scaled_jpeg() {
        let data = picture(640, 400, 2600);
        let pixels = Pixels {
            data: &data,
            width: 640,
            height: 400,
            stride: 2600,
        };
        let good = jpeg(pixels, (320, 320), 0.75).unwrap();
        assert_eq!(size(&good), (320, 200));
        assert_eq!(good[good.len() - 2..], [0xff, 0xd9]);
        let small = jpeg(pixels, (320, 320), 0.2).unwrap();
        assert!(small.len() < good.len() && good.len() < 15_000);
        assert_eq!(size(&jpeg(pixels, (9999, 9999), 0.75).unwrap()), (640, 400));
    }

    #[test]
    fn refuses_an_incomplete_picture() {
        let data = picture(64, 40, 256);
        let pixels = Pixels {
            data: &data[..data.len() - 1],
            width: 64,
            height: 40,
            stride: 256,
        };
        assert!(jpeg(pixels, (64, 64), 0.75).is_err());
        let narrow = Pixels {
            data: &data,
            stride: 255,
            ..pixels
        };
        assert!(jpeg(narrow, (64, 64), 0.75).is_err());
    }
}
