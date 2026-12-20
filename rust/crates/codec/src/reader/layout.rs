//! How a decoded picture lies in memory, and which part of it is to be seen.

use bytes::Bytes;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer2, IMFMediaType, IMFSample, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF2DBuffer_LockFlags_Read, MFNominalRange_0_255,
    MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709,
};
use windows::core::Interface;

use super::{ColorMatrix, PictureFormat};
use crate::mf::{number, pair, with_bytes};

/// `MFVideoTransferMatrix_BT2020_10` and `_12`.
const BT2020: std::ops::RangeInclusive<u32> = 4..=5;

#[derive(Debug, Clone, Copy)]
pub(super) struct Layout {
    /// Of the finished picture.
    pub format: PictureFormat,
    /// How it is stored.
    width: usize,
    height: usize,
    left: usize,
    top: usize,
    /// Quarter turns clockwise that make it upright. Phones store films lying on their side.
    turns: u32,
    /// Rows in memory. Decoders round up, 1080 to 1088 for example.
    rows: usize,
    /// Bytes per row, when the buffer itself does not say.
    stride: usize,
}

impl Layout {
    /// `rotation` is the `MF_MT_VIDEO_ROTATION` of the file.
    pub fn read(media_type: &IMFMediaType, rotation: u32) -> Option<Self> {
        let (stored_width, rows) = pair(media_type, &MF_MT_FRAME_SIZE)?;
        let seen = visible_area(media_type).unwrap_or([0, 0, stored_width, rows]);
        let [left, top, seen_width, seen_height] = seen;
        let inside = u64::from(left) + u64::from(seen_width) <= u64::from(stored_width)
            && u64::from(top) + u64::from(seen_height) <= u64::from(rows);
        let (width, height) = (seen_width & !1, seen_height & !1);
        let shape = pair(media_type, &MF_MT_PIXEL_ASPECT_RATIO)
            .filter(|shape| shape.0 > 0 && shape.1 > 0)
            .unwrap_or((1, 1));
        let turns = rotation / 90 % 4;
        let turned = |(a, b)| if turns % 2 == 1 { (b, a) } else { (a, b) };
        let (shown_width, shown_height) = turned((width, height));
        let format = PictureFormat {
            width: shown_width,
            height: shown_height,
            pixel_shape: turned(shape),
            matrix: matrix(number(media_type, &MF_MT_YUV_MATRIX), seen_height),
            full_range: number(media_type, &MF_MT_VIDEO_NOMINAL_RANGE)
                == Some(MFNominalRange_0_255.0 as u32),
            frames_per_second: pair(media_type, &MF_MT_FRAME_RATE)
                .filter(|rate| rate.0 > 0 && rate.1 > 0)
                .map(|rate| f64::from(rate.0) / f64::from(rate.1)),
        };
        let stride = number(media_type, &MF_MT_DEFAULT_STRIDE).unwrap_or(stored_width);
        (inside && width > 0 && height > 0).then_some(Self {
            format,
            width: width as usize,
            height: height as usize,
            turns,
            left: (left & !1) as usize,
            top: (top & !1) as usize,
            rows: rows as usize,
            stride: stride.max(stored_width) as usize,
        })
    }

    /// `None` when the buffer is too small for the picture.
    pub fn copy(&self, sample: &IMFSample) -> windows::core::Result<Option<Bytes>> {
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }?;
        let Ok(buffer) = buffer.cast::<IMF2DBuffer2>() else {
            return with_bytes(sample, |bytes| self.pack(bytes, self.stride));
        };
        let (mut first, mut pitch) = (std::ptr::null_mut(), 0);
        let (mut start, mut length) = (std::ptr::null_mut(), 0);
        unsafe {
            buffer.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut first,
                &mut pitch,
                &mut start,
                &mut length,
            )?;
            let before = (first as usize).wrapping_sub(start as usize);
            // A negative pitch means upside down, which NV12 never is.
            let packed = usize::try_from(pitch).ok().and_then(|stride| {
                let rest = (length as usize).checked_sub(before)?;
                // Inside the locked buffer, and read before it is unlocked.
                self.pack(std::slice::from_raw_parts(first, rest), stride)
            });
            buffer.Unlock2D()?;
            Ok(packed)
        }
    }

    fn pack(&self, bytes: &[u8], stride: usize) -> Option<Bytes> {
        let (width, height) = (self.width, self.height);
        let mut out = Vec::with_capacity(width * height * 3 / 2);
        let colour = stride * self.rows;
        for (from, count) in [
            (stride * self.top + self.left, height),
            (colour + stride * (self.top / 2) + self.left, height / 2),
        ] {
            for row in 0..count {
                let at = from + row * stride;
                out.extend_from_slice(bytes.get(at..at + width)?);
            }
        }
        if self.turns == 0 {
            return Some(out.into());
        }
        let mut upright = Vec::with_capacity(out.len());
        let (luma, colour) = out.split_at(width * height);
        turn::<1>(luma, width, self.turns, &mut upright);
        turn::<2>(colour, width / 2, self.turns, &mut upright);
        Some(upright.into())
    }
}

/// Turns a plane clockwise. `N` is the number of bytes that belong together.
fn turn<const N: usize>(plane: &[u8], width: usize, turns: u32, out: &mut Vec<u8>) {
    let plane = plane.as_chunks::<N>().0;
    let height = plane.len() / width;
    let (columns, rows) = match turns {
        2 => (width, height),
        _ => (height, width),
    };
    for y in 0..rows {
        for x in 0..columns {
            let (from_x, from_y) = match turns {
                1 => (y, height - 1 - x),
                2 => (width - 1 - x, height - 1 - y),
                _ => (width - 1 - y, x),
            };
            out.extend_from_slice(&plane[from_y * width + from_x]);
        }
    }
}

/// Left, top, width and height from an `MFVideoArea`: two offsets of a fraction and a whole
/// number with 16 bits each, then the size with 32 bits each.
fn visible_area(media_type: &IMFMediaType) -> Option<[u32; 4]> {
    let (mut area, mut length) = ([0; 16], 0);
    unsafe {
        media_type.GetBlob(
            &MF_MT_MINIMUM_DISPLAY_APERTURE,
            &mut area,
            Some(&mut length),
        )
    }
    .ok()?;
    if length as usize != area.len() {
        return None;
    }
    let offset = |at: usize| u32::from(u16::from_le_bytes([area[at], area[at + 1]]));
    let size = |at: usize| u32::from_le_bytes([area[at], area[at + 1], area[at + 2], area[at + 3]]);
    Some([offset(2), offset(6), size(8), size(12)])
}

/// Files without this information use BT.709 from 720 lines on, as every player assumes.
fn matrix(said: Option<u32>, height: u32) -> ColorMatrix {
    match said {
        Some(said) if said == MFVideoTransferMatrix_BT709.0 as u32 => ColorMatrix::Bt709,
        Some(said) if said == MFVideoTransferMatrix_BT601.0 as u32 => ColorMatrix::Bt601,
        Some(said) if BT2020.contains(&said) => ColorMatrix::Bt2020,
        _ if height >= 720 => ColorMatrix::Bt709,
        _ => ColorMatrix::Bt601,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_pictures_upright() {
        let turned = |turns| {
            let mut out = Vec::new();
            turn::<1>(&[1, 2, 3, 4, 5, 6], 3, turns, &mut out);
            out
        };
        assert_eq!(turned(1), [4, 1, 5, 2, 6, 3]);
        assert_eq!(turned(2), [6, 5, 4, 3, 2, 1]);
        assert_eq!(turned(3), [3, 6, 2, 5, 1, 4]);
        let mut out = Vec::new();
        turn::<2>(&[1, 2, 3, 4], 2, 2, &mut out);
        assert_eq!(out, [3, 4, 1, 2]);
    }

    #[test]
    fn takes_the_visible_part_out_of_a_padded_picture() {
        let layout = Layout {
            format: PictureFormat {
                width: 4,
                height: 2,
                pixel_shape: (1, 1),
                matrix: ColorMatrix::Bt709,
                full_range: false,
                frames_per_second: None,
            },
            width: 4,
            height: 2,
            left: 2,
            top: 2,
            turns: 0,
            rows: 6,
            stride: 8,
        };
        let bytes: Vec<u8> = (0..8 * 9).collect();
        let picture = layout.pack(&bytes, 8).unwrap();
        assert_eq!(*picture, [18, 19, 20, 21, 26, 27, 28, 29, 58, 59, 60, 61]);
        assert_eq!(layout.pack(&bytes[..61], 8), None);
    }
}
