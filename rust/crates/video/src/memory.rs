//! What takes the place of a graphics device on Linux: ordinary memory. Capture, scaling and the
//! encoders all read and write there; an encoder in a graphics card fetches its pictures itself.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::capture::CaptureTarget;
use crate::error::Result;

/// Tells encoders in graphics cards apart, until the next restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AdapterId {
    pub low: u32,
    pub high: i32,
}

#[derive(Debug, Clone)]
pub struct Adapter {
    pub id: AdapterId,
    pub name: String,
    /// Monitors that this adapter drives.
    pub monitors: Vec<isize>,
}

/// Stands for ordinary memory where Windows has a graphics adapter.
static MEMORY: Adapter = Adapter {
    id: AdapterId { low: 0, high: 0 },
    name: String::new(),
    monitors: Vec::new(),
};

/// Always empty: no picture is kept on a graphics card on Linux.
pub fn adapters() -> Result<Vec<Adapter>> {
    Ok(Vec::new())
}

/// Every source is captured into ordinary memory.
pub(crate) fn adapter_of(_: Option<CaptureTarget>, _: &[Adapter]) -> Option<&Adapter> {
    Some(&MEMORY)
}

/// Every encoder takes its pictures from ordinary memory.
pub(crate) fn adapter_with(_: AdapterId, _: &[Adapter]) -> Option<&Adapter> {
    Some(&MEMORY)
}

pub(crate) struct Device {
    pub adapter: AdapterId,
}

impl Device {
    pub fn open(adapter: &Adapter) -> Result<Self> {
        Ok(Self {
            adapter: adapter.id,
        })
    }

    pub fn is_lost(&self) -> bool {
        false
    }
}

/// Buffers that are used again and again, up to a number.
pub(crate) struct Pool<T> {
    shared: Arc<Mutex<Shelf<T>>>,
    limit: usize,
}

struct Shelf<T> {
    free: Vec<T>,
    /// Free ones and those that are lent.
    made: usize,
}

impl<T> Pool<T> {
    pub fn new(limit: usize) -> Self {
        let shelf = Shelf {
            free: Vec::new(),
            made: 0,
        };
        Self {
            shared: Arc::new(Mutex::new(shelf)),
            limit,
        }
    }

    /// None when all are in use.
    pub fn take(&self, make: impl FnOnce() -> Result<T>) -> Result<Option<Lease<T>>> {
        let mut shelf = self.shared.lock();
        let item = match shelf.free.pop() {
            Some(item) => item,
            None if shelf.made >= self.limit => return Ok(None),
            None => {
                let item = make()?;
                shelf.made += 1;
                item
            }
        };
        Ok(Some(Lease {
            item: Some(item),
            shared: Arc::clone(&self.shared),
        }))
    }
}

/// A buffer of a [`Pool`], which it returns to when dropped. That may be after the end of the pool.
pub(crate) struct Lease<T> {
    /// None only while dropped.
    item: Option<T>,
    shared: Arc<Mutex<Shelf<T>>>,
}

impl<T> Deref for Lease<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.item.as_ref().expect("a lease has its buffer")
    }
}

impl<T> DerefMut for Lease<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.item.as_mut().expect("a lease has its buffer")
    }
}

impl<T: AsRef<[u8]>> AsRef<[u8]> for Lease<T> {
    fn as_ref(&self) -> &[u8] {
        self.deref().as_ref()
    }
}

impl<T> Drop for Lease<T> {
    fn drop(&mut self) {
        let item = self.item.take();
        self.shared.lock().free.extend(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_come_back() {
        let pool = Pool::new(2);
        let take = || pool.take(|| Ok(vec![0u8; 4])).unwrap();
        let mut first = take().unwrap();
        first[0] = 7;
        let second = take().unwrap();
        assert!(take().is_none());
        let shared = bytes::Bytes::from_owner(first);
        let other = shared.clone();
        drop(shared);
        assert!(take().is_none());
        drop(other);
        assert_eq!(take().unwrap()[0], 7);
        // One that outlives its pool is freed all the same.
        drop(pool);
        drop(second);
    }
}
