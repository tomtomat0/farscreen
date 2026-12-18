//! Icons from the bytes of an .ico file, so they need no file or resource of their own.

use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, HICON, LR_DEFAULTCOLOR,
};

use crate::error::{Result, ShellError};

pub struct Icon(HICON);

impl Icon {
    pub fn handle(&self) -> HICON {
        self.0
    }

    /// Picks the image nearest to `size` pixels, preferring a bigger one, and scales it.
    pub fn from_ico(name: &str, ico: &[u8], size: i32) -> Result<Self> {
        let image = pick(ico, size).ok_or_else(|| ShellError::Asset(name.to_owned()))?;
        const ICON_FORMAT: u32 = 0x0003_0000;
        // SAFETY: the slice is valid for the call, and Windows copies what it needs.
        let icon = unsafe {
            CreateIconFromResourceEx(image, true, ICON_FORMAT, size, size, LR_DEFAULTCOLOR)
        }?;
        Ok(Self(icon))
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: created by CreateIconFromResourceEx and owned by this value alone.
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

/// ICONDIR: reserved, type, count (u16 each), then entries of 16 bytes ending in size and offset.
fn pick(ico: &[u8], size: i32) -> Option<&[u8]> {
    let count = usize::from(u16::from_le_bytes(ico.get(4..6)?.try_into().ok()?));
    let entry = ico
        .get(6..6 + count * 16)?
        .as_chunks::<16>()
        .0
        .iter()
        .min_by_key(|e| {
            let width = if e[0] == 0 { 256 } else { i32::from(e[0]) };
            (width < size, (width - size).abs())
        })?;
    let number =
        |at: usize| Some(u32::from_le_bytes(entry.get(at..at + 4)?.try_into().ok()?) as usize);
    let (length, offset) = (number(8)?, number(12)?);
    ico.get(offset..offset.checked_add(length)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_next_bigger_image() {
        let mut ico = vec![0, 0, 1, 0, 3, 0];
        for (i, width) in [16u8, 32, 48].iter().enumerate() {
            ico.extend([
                *width,
                *width,
                0,
                0,
                1,
                0,
                32,
                0,
                1,
                0,
                0,
                0,
                54 + i as u8,
                0,
                0,
                0,
            ]);
        }
        ico.extend([16, 32, 48]);
        for (size, expected) in [(16, 16), (20, 32), (40, 48), (64, 48)] {
            assert_eq!(pick(&ico, size), Some(&[expected][..]));
        }
        assert_eq!(pick(&ico[..20], 16), None);
        assert_eq!(pick(&[], 16), None);
    }
}
