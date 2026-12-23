//! Scaling by area and the crate `jpeg-encoder`.

use bytes::Bytes;
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

use super::Pixels;
use crate::error::{CodecError, Result};

const WHAT: &str = "make a JPEG picture";

/// Fixed-point one of the weights. Those of one target pixel add up to it.
const ONE: u32 = 1 << 12;

/// `to` is not larger than the picture, `quality` goes from 0 to 1.
pub(super) fn encode(pixels: Pixels<'_>, to: (u32, u32), quality: f32) -> Result<Bytes> {
    let size = |side: u32| {
        u16::try_from(side).map_err(|_| CodecError::Parameters("the picture is too large"))
    };
    let (width, height) = (size(to.0)?, size(to.1)?);
    let small = scale(pixels, to);
    let quality = (quality * 100.0).round().clamp(1.0, 100.0) as u8;
    let mut out = Vec::with_capacity(small.len() / 8 + 1024);
    let mut encoder = Encoder::new(&mut out, quality);
    // Like Windows, whatever the quality. The default gives good ones more colour, and more bytes.
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    (encoder.encode(&small, width, height, ColorType::Bgr))
        .map_err(|err| CodecError::system(WHAT, err))?;
    Ok(out.into())
}

/// How much every source pixel gives to one target pixel, from the first one that gives anything.
struct Share {
    first: usize,
    weights: Vec<u32>,
}

/// Every target pixel is the average of the area that it covers.
fn shares(from: u32, to: u32) -> Vec<Share> {
    let (from, to) = (u64::from(from), u64::from(to));
    let share = |n: u64| {
        // In units of 1/to source pixels.
        let (begin, end) = (n * from, (n + 1) * from);
        let first = begin / to;
        let last = (end - 1) / to;
        let part = |at: u64| end.min(at * to) - begin;
        // Differences of rounded sums, so that nothing is lost.
        let fixed = |at: u64| (part(at) * u64::from(ONE) + from / 2) / from;
        let weights = (first..=last).map(|at| {
            let before = if at == first { 0 } else { fixed(at) };
            (fixed(at + 1) - before) as u32
        });
        Share {
            first: first as usize,
            weights: weights.collect(),
        }
    };
    (0..to).map(share).collect()
}

/// Rows of BGR without gaps.
fn scale(pixels: Pixels<'_>, to: (u32, u32)) -> Vec<u8> {
    let across = shares(pixels.width, to.0);
    let down = shares(pixels.height, to.1);
    let row_bytes = pixels.width as usize * 4;
    let mut out = Vec::with_capacity(to.0 as usize * to.1 as usize * 3);
    // First down, which is one operation for whole rows and therefore quick.
    let mut sums = vec![0u32; row_bytes];
    for Share { first, weights } in &down {
        sums.fill(0);
        for (n, weight) in weights.iter().enumerate() {
            let begin = (first + n) * pixels.stride as usize;
            let row = &pixels.data[begin..begin + row_bytes];
            for (sum, value) in sums.iter_mut().zip(row) {
                *sum += u32::from(*value) * weight;
            }
        }
        let (columns, _) = sums.as_chunks::<4>();
        for Share { first, weights } in &across {
            let mut color = [0u64; 3];
            for (column, weight) in columns[*first..].iter().zip(weights) {
                for (sum, value) in color.iter_mut().zip(column) {
                    *sum += u64::from(*value) * u64::from(*weight);
                }
            }
            let half = 1u64 << 23;
            out.extend(color.map(|sum| ((sum + half) >> 24) as u8));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_are_complete_and_follow_each_other() {
        for (from, to) in [
            (1, 1),
            (640, 320),
            (1920, 320),
            (1080, 213),
            (7, 5),
            (5000, 1),
        ] {
            let shares = shares(from, to);
            assert_eq!(shares.len(), to as usize);
            for share in &shares {
                assert_eq!(share.weights.iter().sum::<u32>(), ONE, "{from} to {to}");
            }
            let last = shares.last().unwrap();
            assert_eq!(last.first + last.weights.len(), from as usize);
        }
    }

    #[test]
    fn averages_colours_and_ignores_alpha() {
        // Two rows of three pixels with a gap after each, black and white in turns.
        let mut data = [9; 2 * 16];
        for (n, value) in [0, 255, 255, 255, 0, 0].into_iter().enumerate() {
            let at = n / 3 * 16 + n % 3 * 4;
            data[at..at + 4].copy_from_slice(&[value, value / 5, value, 77]);
        }
        let pixels = Pixels {
            data: &data,
            width: 3,
            height: 2,
            stride: 16,
        };
        assert_eq!(scale(pixels, (1, 1)), [128, 26, 128]);
        assert_eq!(scale(pixels, (3, 1))[..3], [128, 26, 128]);
        let same = scale(pixels, (3, 2));
        assert_eq!(same[..6], [0, 0, 0, 255, 51, 255]);
        assert_eq!(same[15..], [0, 0, 0]);
    }

    #[test]
    #[ignore = "prints how long pictures take"]
    fn speed() {
        for (width, height) in [(640, 400), (1920, 1080), (3840, 2160)] {
            let data: Vec<u8> = (0..width * height * 4)
                .map(|n: u32| (n.wrapping_mul(2_654_435_761) >> 27) as u8 + (n / 9000) as u8 % 200)
                .collect();
            let pixels = Pixels {
                data: &data,
                width,
                height,
                stride: width * 4,
            };
            let began = std::time::Instant::now();
            let bytes = super::super::jpeg(pixels, (320, 320), 0.75).unwrap().len();
            println!("{width}x{height}: {bytes} bytes in {:?}", began.elapsed());
        }
    }
}
