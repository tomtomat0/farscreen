//! JPEG pictures from the crate `jpeg-encoder`.

use bytes::Bytes;
use jpeg_encoder::{ColorType, Encoder};

use crate::error::{Context, Result, VideoError};
use crate::geometry::Size;

/// `pixels` are BGRA rows without gaps; alpha is ignored. Scales from `from` to `to`.
pub(crate) fn encode(pixels: &[u8], from: Size, to: Size, quality: f32) -> Result<Bytes> {
    const WHAT: &str = "make a JPEG picture";
    let (width, height) = (u16::try_from(to.width), u16::try_from(to.height));
    let (Ok(width), Ok(height)) = (width, height) else {
        return Err(VideoError::BadPicture("it is too large for a JPEG"));
    };
    if pixels.len() < from.width as usize * from.height as usize * 4 {
        return Err(VideoError::BadPicture("it has too few bytes"));
    }
    let scaled = (from != to).then(|| scale(pixels, from, to));
    let mut out = Vec::new();
    let quality = (quality * 100.0).round().clamp(1.0, 100.0) as u8;
    Encoder::new(&mut out, quality)
        .encode(
            scaled.as_deref().unwrap_or(pixels),
            width,
            height,
            ColorType::Bgra,
        )
        .context(WHAT)?;
    Ok(out.into())
}

/// Every new pixel is the average of the area it covers, or a copy when the picture grows.
fn scale(pixels: &[u8], from: Size, to: Size) -> Vec<u8> {
    let across = parts(from.width, to.width);
    let down = parts(from.height, to.height);
    let row = from.width as usize * 4;
    let mut out = Vec::with_capacity(across.len() * down.len() * 4);
    for (top, bottom) in down {
        for (left, right) in &across {
            let mut sums = [0u32; 4];
            for y in top..bottom {
                for pixel in pixels[y * row..][left * 4..right * 4].as_chunks::<4>().0 {
                    for (sum, value) in sums.iter_mut().zip(pixel) {
                        *sum += u32::from(*value);
                    }
                }
            }
            let count = ((bottom - top) * (right - left)) as u32;
            out.extend(sums.map(|sum| ((sum + count / 2) / count) as u8));
        }
    }
    out
}

/// Which old rows or columns, from and up to, belong to each new one.
fn parts(from: u32, to: u32) -> Vec<(usize, usize)> {
    let edge = |n: u32| (u64::from(n) * u64::from(from) / u64::from(to.max(1))) as usize;
    (0..to)
        .map(|n| (edge(n), edge(n + 1).max(edge(n) + 1)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_averages() {
        let pixels = [[0, 0, 0, 255], [200, 100, 50, 255]].concat();
        let one = scale(&pixels, Size::new(2, 1), Size::new(1, 1));
        assert_eq!(one, [100, 50, 25, 255]);
        let wide = scale(&pixels, Size::new(2, 1), Size::new(4, 2));
        assert_eq!(wide.len(), 32);
        assert_eq!(wide[4..12], pixels[..]);
        assert_eq!(parts(5, 2), [(0, 2), (2, 5)]);
    }
}
