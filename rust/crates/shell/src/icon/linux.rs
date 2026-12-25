//! Pictures as bytes, for the tray, notifications and windows.

use super::pick;
use crate::error::{Result, ShellError};

/// Sizes that trays ask for, up to twice the usual ones.
const TRAY_SIZES: [i32; 5] = [16, 22, 24, 32, 48];
/// The ink of the icons for light panels.
const OUTLINE: [f32; 3] = [22.0, 24.0, 29.0];

#[derive(Clone, PartialEq)]
pub(crate) struct Picture {
    pub width: i32,
    pub height: i32,
    /// Without gaps between the rows; colours are not multiplied with alpha.
    pub rgba: Vec<u8>,
}

impl Picture {
    /// The image nearest to `size`, preferring a bigger one. It is not scaled.
    pub fn from_ico(name: &str, ico: &[u8], size: i32) -> Result<Self> {
        pick(ico, size)
            .and_then(Self::from_png)
            .ok_or_else(|| ShellError::Asset(name.to_owned()))
    }

    pub fn for_tray(name: &str, ico: &[u8]) -> Result<Vec<Self>> {
        let mut all: Vec<Self> = Vec::new();
        for size in TRAY_SIZES {
            let picture = Self::from_ico(name, ico, size)?;
            if all.iter().all(|p| p.width != picture.width) {
                all.push(picture);
            }
        }
        Ok(all)
    }

    /// The images in our .ico files are all PNG.
    fn from_png(png: &[u8]) -> Option<Self> {
        let mut surface = cairo::ImageSurface::create_from_png(&mut &*png).ok()?;
        let (width, height) = (surface.width(), surface.height());
        let (stride, alpha) = (surface.stride(), surface.format() == cairo::Format::ARgb32);
        if !alpha && surface.format() != cairo::Format::Rgb24 {
            return None;
        }
        let data = surface.data().ok()?;
        let rows = data.chunks(usize::try_from(stride).ok()?);
        let rgba = rows
            .flat_map(|row| row.as_chunks::<4>().0.iter().take(width as usize))
            .flat_map(|pixel| {
                // Multiplied with alpha, in the byte order of the machine.
                let [a, r, g, b] = u32::from_ne_bytes(*pixel).to_be_bytes();
                let a = if alpha { a } else { 255 };
                let full = |c: u8| match a {
                    0 => 0,
                    _ => ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8,
                };
                [full(r), full(g), full(b), a]
            })
            .collect();
        Some(Self {
            width,
            height,
            rgba,
        })
    }

    /// Draws a dark line around a light picture, which hides on dark ground and shows it on light ground.
    pub fn outline(&mut self) {
        // One pixel for the usual sizes, and more for bigger ones.
        let line = (self.width / 24).max(1);
        let (width, height, from) = (self.width, self.height, self.rgba.clone());
        let alpha = |x: i32, y: i32| match (0..width).contains(&x) && (0..height).contains(&y) {
            true => f32::from(from[((y * width + x) * 4 + 3) as usize]) / 255.0,
            false => 0.0,
        };
        for (at, pixel) in self.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (at as i32 % width, at as i32 / width);
            let mut near = 0.0f32;
            for (dx, dy) in (-line..=line).flat_map(|dx| (-line..=line).map(move |dy| (dx, dy))) {
                let far = f32::hypot(dx as f32, dy as f32) - line as f32;
                near = near.max(alpha(x + dx, y + dy) * (1.0 - far).clamp(0.0, 1.0));
            }
            // The picture lies on the line.
            let own = alpha(x, y);
            let all = own + near * (1.0 - own);
            if all == 0.0 {
                continue;
            }
            for (colour, dark) in pixel.iter_mut().zip(OUTLINE) {
                let mixed = f32::from(*colour) * own + dark * (all - own);
                *colour = (mixed / all).round() as u8;
            }
            pixel[3] = (all * 255.0).round() as u8;
        }
    }

    /// As a StatusNotifierItem has it: ARGB in network byte order.
    pub fn argb(&self) -> Vec<u8> {
        let mut data = self.rgba.clone();
        data.as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|p| p.rotate_right(1));
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_keeps_its_colours() {
        let mut png = Vec::new();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 3, 2).unwrap();
        let paint = cairo::Context::new(&surface).unwrap();
        paint.set_source_rgba(1.0, 0.5, 0.0, 0.5);
        paint.rectangle(0.0, 0.0, 1.0, 1.0);
        paint.fill().unwrap();
        surface.write_to_png(&mut png).unwrap();
        // One image: type 1, count 1, 3 x 2, then size and offset.
        let mut ico = vec![0, 0, 1, 0, 1, 0, 3, 2, 0, 0, 1, 0, 32, 0];
        ico.extend((png.len() as u32).to_le_bytes());
        ico.extend(22u32.to_le_bytes());
        ico.extend(png);
        let all = Picture::for_tray("test", &ico).unwrap();
        let [picture] = all.as_slice() else {
            panic!("{} pictures", all.len());
        };
        assert_eq!((picture.width, picture.height), (3, 2));
        assert_eq!(picture.rgba.len(), 24);
        let [r, g, b, a] = picture.rgba[..4] else {
            unreachable!()
        };
        assert!(r >= 254 && (126..=130).contains(&g) && b == 0 && (127..=128).contains(&a));
        assert!(picture.rgba[4..].iter().all(|b| *b == 0));
        assert_eq!(picture.argb()[..4], [a, r, g, b]);
        assert!(Picture::for_tray("test", b"no icon").is_err());
    }
    /// On a light panel only the line is seen, on a dark one only the picture.
    #[test]
    fn an_outlined_picture_is_seen_on_every_ground() {
        for (size, line) in [(22, 1), (24, 1), (48, 2)] {
            // White from here to the end of the middle row.
            let start = 8;
            let mut rgba = vec![0; (size * size * 4) as usize];
            let row = size / 2 * size;
            for x in start..size {
                let at = ((row + x) * 4) as usize;
                rgba[at..at + 4].fill(255);
            }
            let (width, height) = (size, size);
            let mut picture = Picture {
                width,
                height,
                rgba,
            };
            picture.outline();
            let pixel = |x: i32, y: i32| &picture.rgba[((y * size + x) * 4) as usize..][..4];
            assert_eq!(pixel(size - 1, size / 2), [255; 4]);
            for near in [(start - line, size / 2), (size - 1, size / 2 - line)] {
                assert_eq!(pixel(near.0, near.1), [22, 24, 29, 255], "{size}");
            }
            for far in [
                (start - line - 1, size / 2),
                (size - 1, size / 2 + line + 1),
            ] {
                assert_eq!(pixel(far.0, far.1), [0; 4], "{size}");
            }
        }
    }
}
