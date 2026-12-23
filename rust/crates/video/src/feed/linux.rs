//! Fed pictures stay where they are.

use std::sync::Arc;

use super::{Content, Fed, FeedPicture};
use crate::capture::Picture;
use crate::device::Device;
use crate::error::Result;
use crate::planes::Planes;

impl FeedPicture {
    pub(super) fn in_memory(&self) -> Result<Planes> {
        let Content::Memory(planes) = &self.content;
        Ok(planes.clone())
    }
}

/// Makes pictures for the converter out of fed ones, without copying them.
#[derive(Default)]
pub(crate) struct Uploader {
    shown: Option<Arc<Picture>>,
}

impl Uploader {
    pub fn show(&mut self, _: &Arc<Device>, fed: &Fed) -> Result<Arc<Picture>> {
        if let Some(shown) = &self.shown
            && shown.id == fed.id
        {
            return Ok(Arc::clone(shown));
        }
        let picture = Arc::new(Picture::fed(
            fed.picture.in_memory()?,
            fed.picture.size,
            fed.picture.format,
            (fed.id, fed.picture.time, fed.arrived),
        ));
        self.shown = Some(Arc::clone(&picture));
        Ok(picture)
    }
}
