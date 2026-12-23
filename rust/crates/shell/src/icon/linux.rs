//! Pictures as bytes, for the tray, notifications and windows.

use super::pick;
use crate::error::{Result, ShellError};

/// Sizes that trays ask for, up to twice the usual ones.
const TRAY_SIZES: [i32; 5] = [16, 22, 24, 32, 48];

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
}
