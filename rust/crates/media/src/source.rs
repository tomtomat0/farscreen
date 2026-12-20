//! Bounded random access to a file, or to bytes in tests. Parsers only see [`ByteSource`], so a
//! damaged file can never make them read more than they ask for, and never more than
//! [`MAX_READ`]. Reads are synchronous: probing runs on the blocking pool.

use std::fs::File;
use std::io;
use std::path::Path;

/// Largest single read a parser may request.
pub const MAX_READ: usize = 16 * 1024 * 1024;

/// Random access to bytes of a known size.
pub trait ByteSource {
    /// Size in bytes.
    fn size(&self) -> u64;
    /// Up to `length` bytes from `position`; shorter at the end, empty past it.
    fn read(&self, position: u64, length: u64) -> io::Result<Vec<u8>>;
}

/// Bytes in memory.
pub struct BufferSource(Vec<u8>);

impl BufferSource {
    /// A source over `data`.
    pub fn new(data: impl Into<Vec<u8>>) -> Self {
        Self(data.into())
    }
}

impl ByteSource for BufferSource {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }

    fn read(&self, position: u64, length: u64) -> io::Result<Vec<u8>> {
        let (start, want) = clamp(position, length, self.size());
        let start = usize::try_from(start).unwrap_or(usize::MAX);
        let end = start.saturating_add(want);
        Ok(self.0.get(start..end).unwrap_or_default().to_vec())
    }
}

/// A file opened for reading.
pub struct FileSource {
    file: File,
    size: u64,
}

impl FileSource {
    /// Opens `path` and reads its size.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        Ok(Self { file, size })
    }
}

impl ByteSource for FileSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, position: u64, length: u64) -> io::Result<Vec<u8>> {
        let (start, want) = clamp(position, length, self.size);
        if want == 0 {
            return Ok(Vec::new());
        }
        let mut buffer = vec![0; want];
        let mut filled = 0;
        while let Some(rest) = buffer.get_mut(filled..)
            && !rest.is_empty()
        {
            let read = read_at(&self.file, rest, at(start, filled as u64))?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        buffer.truncate(filled);
        Ok(buffer)
    }
}

/// A read at a position that needs no `&mut`, so the source can be shared.
#[cfg(windows)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buffer, offset)
}

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buffer, offset)
}

/// Start and length of a read, both inside the source and the length at most [`MAX_READ`].
fn clamp(position: u64, length: u64, size: u64) -> (u64, usize) {
    let start = position.min(size);
    let want = length.min(MAX_READ as u64).min(size - start);
    (start, usize::try_from(want).unwrap_or(0))
}

// ---- helpers for the parsers ----------------------------------------------------------------------

/// Latin-1 text of `b[start..end]`, clamped to the buffer.
pub(crate) fn ascii(b: &[u8], start: usize, end: usize) -> String {
    sub(b, start, end).iter().map(|&c| char::from(c)).collect()
}

/// Whether `b[at..]` begins with `tag`.
pub(crate) fn has(b: &[u8], at: usize, tag: &[u8]) -> bool {
    b.get(at..).is_some_and(|rest| rest.starts_with(tag))
}

/// `b[start..end]`, clamped to the buffer; empty when the range is empty or outside.
pub(crate) fn sub(b: &[u8], start: usize, end: usize) -> &[u8] {
    let end = end.min(b.len());
    b.get(start.min(end)..end).unwrap_or_default()
}

/// The byte at `o`, or 0 outside the buffer.
pub(crate) fn u8_at(b: &[u8], o: usize) -> u8 {
    b.get(o).copied().unwrap_or(0)
}

fn array<const N: usize>(b: &[u8], o: usize) -> Option<[u8; N]> {
    b.get(o..o.checked_add(N)?)?.try_into().ok()
}

/// Big-endian `u16` at `o`, or 0 when it does not fit.
pub(crate) fn u16be(b: &[u8], o: usize) -> u16 {
    array(b, o).map_or(0, u16::from_be_bytes)
}

/// Big-endian `u32` at `o`, or 0 when it does not fit.
pub(crate) fn u32be(b: &[u8], o: usize) -> u32 {
    array(b, o).map_or(0, u32::from_be_bytes)
}

/// Big-endian `u64` at `o`, or 0 when it does not fit.
pub(crate) fn u64be(b: &[u8], o: usize) -> u64 {
    array(b, o).map_or(0, u64::from_be_bytes)
}

/// Little-endian `u16` at `o`, or 0 when it does not fit.
pub(crate) fn u16le(b: &[u8], o: usize) -> u16 {
    array(b, o).map_or(0, u16::from_le_bytes)
}

/// Little-endian `u32` at `o`, or 0 when it does not fit.
pub(crate) fn u32le(b: &[u8], o: usize) -> u32 {
    array(b, o).map_or(0, u32::from_le_bytes)
}

/// Little-endian `i32` at `o`, or 0 when it does not fit.
pub(crate) fn i32le(b: &[u8], o: usize) -> i32 {
    array(b, o).map_or(0, i32::from_le_bytes)
}

/// Little-endian `u64` at `o`, or 0 when it does not fit.
pub(crate) fn u64le(b: &[u8], o: usize) -> u64 {
    array(b, o).map_or(0, u64::from_le_bytes)
}

/// A finite positive number, or `None`.
pub(crate) fn positive(n: f64) -> Option<f64> {
    (n.is_finite() && n > 0.0).then_some(n)
}

/// A count above zero, or `None`.
pub(crate) fn nonzero(n: impl Into<u64>) -> Option<u32> {
    let n = n.into();
    (n > 0).then(|| u32::try_from(n).unwrap_or(u32::MAX))
}

/// Position `a + b` in a file, saturating instead of overflowing on damaged sizes.
pub(crate) fn at(a: u64, b: impl Into<u64>) -> u64 {
    a.saturating_add(b.into())
}

/// A file position as an index into a buffer that starts at file position 0.
pub(crate) fn index(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_are_clamped_to_the_source() {
        let src = BufferSource::new(vec![1, 2, 3, 4]);
        assert_eq!(src.read(1, 2).unwrap(), vec![2, 3]);
        assert_eq!(src.read(3, 100).unwrap(), vec![4]);
        assert!(src.read(9, 1).unwrap().is_empty());
        assert!(src.read(u64::MAX, u64::MAX).unwrap().is_empty());
        assert_eq!(u32be(&[1, 2, 3], 0), 0);
        assert_eq!(u16be(&[1, 2, 3], usize::MAX), 0);
        assert_eq!(ascii(b"abc", 2, 1), "");
    }
}
