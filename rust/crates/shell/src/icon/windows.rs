//! Icon handles.

use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, HICON, LR_DEFAULTCOLOR,
};

use super::pick;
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
