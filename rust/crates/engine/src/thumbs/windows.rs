//! `BitBlt` of the screen, `PrintWindow` of a window, scaled and packed as JPEG. `PrintWindow` can
//! wait for ever on a window that hangs.

use bytes::Bytes;
use farscreen_video::CaptureTarget;
use farscreen_video::sources::SourceInfo;

use super::{BOX, fit};

const QUALITY: f32 = 0.75;

/// Physical pixels on every monitor, for this thread only.
pub(super) fn prepare_thread() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    // SAFETY: changes only the calling thread.
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// The real grabber, with GDI.
pub fn grab(source: &SourceInfo) -> Option<Bytes> {
    let pixels = match source.target {
        CaptureTarget::Monitor(handle) => gdi::monitor(handle),
        CaptureTarget::Window(handle) => gdi::window(handle),
    };
    let (data, width, height) = pixels?;
    let picture = farscreen_codec::Pixels {
        data: &data,
        width,
        height,
        stride: width * 4,
    };
    match farscreen_codec::jpeg(picture, BOX, QUALITY) {
        Ok(jpeg) => Some(jpeg),
        Err(err) => {
            tracing::debug!(%err, "no thumbnail");
            None
        }
    }
}

mod gdi {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, GetMonitorInfoW, HALFTONE,
        HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO, ReleaseDC, SRCCOPY, SelectObject,
        SetStretchBltMode, StretchBlt,
    };
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, IsHungAppWindow, IsIconic, IsWindow, PW_RENDERFULLCONTENT,
    };

    use super::fit;

    /// BGRA rows from the top, with their size.
    type Pixels = (Vec<u8>, u32, u32);

    /// A memory device context with a bitmap, freed on every way out.
    struct Canvas {
        dc: HDC,
        bitmap: HBITMAP,
        old: HGDIOBJ,
        width: u32,
        height: u32,
    }

    impl Canvas {
        fn new(like: HDC, width: u32, height: u32) -> Option<Self> {
            // SAFETY: plain GDI calls; every handle is checked and freed in Drop.
            unsafe {
                let dc = CreateCompatibleDC(Some(like));
                if dc.is_invalid() {
                    return None;
                }
                let bitmap = CreateCompatibleBitmap(like, width as i32, height as i32);
                if bitmap.is_invalid() {
                    let _ = DeleteDC(dc);
                    return None;
                }
                let old = SelectObject(dc, bitmap.into());
                SetStretchBltMode(dc, HALFTONE);
                Some(Self {
                    dc,
                    bitmap,
                    old,
                    width,
                    height,
                })
            }
        }

        /// Copies `from` scaled into this canvas.
        fn draw(&self, from: HDC, x: i32, y: i32, width: u32, height: u32) -> bool {
            // SAFETY: both device contexts are valid for the call.
            unsafe {
                StretchBlt(
                    self.dc,
                    0,
                    0,
                    self.width as i32,
                    self.height as i32,
                    Some(from),
                    x,
                    y,
                    width as i32,
                    height as i32,
                    SRCCOPY,
                )
                .as_bool()
            }
        }

        fn pixels(&self) -> Option<Pixels> {
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: self.width as i32,
                    // Negative: rows from the top.
                    biHeight: -(self.height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut data = vec![0u8; self.width as usize * self.height as usize * 4];
            // SAFETY: the bitmap is not selected into any other DC; `data` has room for all rows.
            let rows = unsafe {
                SelectObject(self.dc, self.old);
                GetDIBits(
                    self.dc,
                    self.bitmap,
                    0,
                    self.height,
                    Some(data.as_mut_ptr().cast()),
                    &mut info,
                    DIB_RGB_COLORS,
                )
            };
            (rows == self.height as i32).then_some((data, self.width, self.height))
        }
    }

    impl Drop for Canvas {
        fn drop(&mut self) {
            // SAFETY: handles made in `new`; selecting the old object back is harmless twice.
            unsafe {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bitmap.into());
                let _ = DeleteDC(self.dc);
            }
        }
    }

    /// The screen's device context, released on every way out.
    struct ScreenDc(HDC);

    impl ScreenDc {
        fn get() -> Option<Self> {
            // SAFETY: the DC of the whole screen.
            let dc = unsafe { GetDC(None) };
            (!dc.is_invalid()).then_some(Self(dc))
        }
    }

    impl Drop for ScreenDc {
        fn drop(&mut self) {
            // SAFETY: from GetDC(None).
            unsafe { ReleaseDC(None, self.0) };
        }
    }

    pub(super) fn monitor(handle: isize) -> Option<Pixels> {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: a stale handle only makes the call fail.
        let found = unsafe { GetMonitorInfoW(HMONITOR(handle as *mut _), &mut info) }.as_bool();
        if !found {
            return None;
        }
        let area = info.rcMonitor;
        let (width, height) = size(area)?;
        let screen = ScreenDc::get()?;
        let (to_width, to_height) = fit(width, height);
        let canvas = Canvas::new(screen.0, to_width, to_height)?;
        canvas
            .draw(screen.0, area.left, area.top, width, height)
            .then(|| canvas.pixels())?
    }

    pub(super) fn window(handle: isize) -> Option<Pixels> {
        let window = HWND(handle as *mut _);
        // SAFETY: plain calls that ask nothing of the window's program.
        unsafe {
            if !IsWindow(Some(window)).as_bool()
                || IsIconic(window).as_bool()
                || IsHungAppWindow(window).as_bool()
            {
                return None;
            }
        }
        let mut area = RECT::default();
        // SAFETY: as above.
        unsafe { GetWindowRect(window, &mut area) }.ok()?;
        let (width, height) = window_size(area)?;
        let screen = ScreenDc::get()?;
        let full = Canvas::new(screen.0, width, height)?;
        // SAFETY: may wait for the window's program; this thread is given up if it does.
        let printed =
            unsafe { PrintWindow(window, full.dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)) };
        if !printed.as_bool() {
            return None;
        }
        let (to_width, to_height) = fit(width, height);
        let small = Canvas::new(screen.0, to_width, to_height)?;
        small
            .draw(full.dc, 0, 0, width, height)
            .then(|| small.pixels())?
    }

    fn size(area: RECT) -> Option<(u32, u32)> {
        let width = u32::try_from(area.right.checked_sub(area.left)?).ok()?;
        let height = u32::try_from(area.bottom.checked_sub(area.top)?).ok()?;
        (width > 0 && height > 0 && width <= 16_384 && height <= 16_384).then_some((width, height))
    }

    fn window_size(area: RECT) -> Option<(u32, u32)> {
        let (width, height) = size(area)?;
        // PrintWindow needs a full bitmap, even though only a thumbnail is returned.
        (u64::from(width) * u64::from(height) <= 7680 * 4320).then_some((width, height))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_thumbnail_cannot_allocate_a_gigabyte_bitmap() {
            let area = RECT {
                left: 0,
                top: 0,
                right: 16_384,
                bottom: 16_384,
            };
            assert_eq!(window_size(area), None);
            let normal = RECT {
                right: 7680,
                bottom: 4320,
                ..area
            };
            assert_eq!(window_size(normal), Some((7680, 4320)));
        }

        #[test]
        fn impossible_window_coordinates_are_rejected_without_overflow() {
            let area = RECT {
                left: i32::MIN,
                top: 0,
                right: i32::MAX,
                bottom: 1,
            };
            assert_eq!(size(area), None);
        }
    }
}
