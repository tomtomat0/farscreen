//! Pictures in ordinary memory.

use bytes::Bytes;

use crate::geometry::Size;

/// A whole picture or texture in ordinary memory, either NV12 or BGRA.
#[derive(Clone)]
pub(crate) struct Planes {
    pub data: Bytes,
    pub stride: usize,
    pub size: Size,
    pub nv12: bool,
}

impl Planes {
    /// Bytes of a row that count, and the number of rows over all planes. NV12 has the rows of
    /// brightness, then half as many rows of colour with the same stride.
    pub fn rows(size: Size, nv12: bool) -> (usize, usize) {
        let (width, height) = (size.width as usize, size.height as usize);
        match nv12 {
            true => (width, height / 2 * 3),
            false => (width * 4, height),
        }
    }

    /// How long `data` has to be.
    pub fn needed(&self) -> usize {
        let (length, rows) = Self::rows(self.size, self.nv12);
        rows.saturating_sub(1) * self.stride + length
    }
}
