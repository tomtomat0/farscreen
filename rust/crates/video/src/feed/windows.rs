//! Fed pictures and the graphics card.

use std::any::Any;
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12};
use windows::core::{IUnknown, Interface};

use super::{Colors, Content, Fed, FeedPicture, PixelFormat};
use crate::capture::Picture;
use crate::clock::Timestamp;
use crate::d3d::{Device, PlaneTexture, read_planes, texture_desc};
use crate::error::{Context, Result, VideoError};
use crate::geometry::Size;
use crate::planes::Planes;

/// An NV12 or BGRA picture on a graphics card.
///
/// On the device of [`VideoEngine::graphics_device`] it is copied on the card. From any other
/// device it goes through ordinary memory, which is slower than [`Nv12`] from the start. The
/// producer's device gets its multithread protection switched on for that.
///
/// [`VideoEngine::graphics_device`]: crate::VideoEngine::graphics_device
pub struct CardPicture {
    pub texture: ID3D11Texture2D,
    /// The picture's place in a texture array.
    pub slice: u32,
    pub width: u32,
    pub height: u32,
    /// Ignored for BGRA.
    pub colors: Colors,
    /// Dropped when the texture is not needed any more. For the sample of a decoder, which would
    /// otherwise use the texture again too early.
    pub keep: Option<Box<dyn Any + Send + Sync>>,
}

impl FeedPicture {
    /// For `time` see [`FeedPicture::nv12`].
    pub fn on_card(time: Timestamp, picture: CardPicture) -> Result<Self> {
        let wrong = |what| Err(VideoError::BadPicture(what));
        let desc = texture_desc(&picture.texture);
        let format = match desc.Format {
            DXGI_FORMAT_NV12 => PixelFormat::Nv12(picture.colors),
            DXGI_FORMAT_B8G8R8A8_UNORM => PixelFormat::Bgra,
            _ => return wrong("its texture is neither NV12 nor BGRA"),
        };
        if picture.slice >= desc.ArraySize || desc.SampleDesc.Count != 1 {
            return wrong("its texture has no such part");
        }
        let (width, height) = (picture.width, picture.height);
        if width == 0 || height == 0 || width > desc.Width || height > desc.Height {
            return wrong("it does not fit its texture");
        }
        Ok(Self {
            time,
            size: Size::new(width, height),
            format,
            content: Content::Card {
                texture: picture.texture,
                slice: picture.slice,
                _keep: picture.keep,
            },
        })
    }

    pub(super) fn in_memory(&self) -> Result<Planes> {
        const WHAT: &str = "read a picture from the producer's graphics device";
        match &self.content {
            Content::Memory(planes) => Ok(planes.clone()),
            Content::Card { texture, slice, .. } => {
                let device = device_of(texture).context(WHAT)?;
                unsafe { device.GetDeviceRemovedReason() }.context(WHAT)?;
                let protection: ID3D11Multithread = device.cast().context(WHAT)?;
                let context = unsafe { device.GetImmediateContext() }.context(WHAT)?;
                let _ = unsafe { protection.SetMultithreadProtected(true) };
                read_planes(&device, &context, texture, *slice)
            }
        }
    }
}

fn device_of(texture: &ID3D11Texture2D) -> windows::core::Result<ID3D11Device> {
    unsafe { texture.GetDevice() }
}

/// Brings fed pictures to the graphics device of a pipeline, into one texture that is used again.
#[derive(Default)]
pub(crate) struct Uploader {
    target: Option<PlaneTexture>,
    /// What the texture shows.
    shown: Option<Arc<Picture>>,
}

impl Uploader {
    /// The result is only good until the next call with another picture.
    pub fn show(&mut self, device: &Arc<Device>, fed: &Fed) -> Result<Arc<Picture>> {
        if let Some(shown) = &self.shown
            && shown.id == fed.id
        {
            return Ok(Arc::clone(shown));
        }
        self.shown = None;
        let texture = match &fed.picture.content {
            Content::Card { texture, slice, .. } if is_on(texture, device) => {
                let desc = texture_desc(texture);
                let target = self.target(device, &desc)?;
                target.copy_from(device, texture, *slice);
                target.texture.clone()
            }
            _ => {
                let planes = fed.picture.in_memory()?;
                let target = self.target(device, &planes.desc())?;
                target.write(device, &planes)?;
                target.texture.clone()
            }
        };
        let picture = Arc::new(Picture::fed(
            texture,
            fed.picture.size,
            fed.picture.format,
            (fed.id, fed.picture.time, fed.arrived),
        ));
        self.shown = Some(Arc::clone(&picture));
        Ok(picture)
    }

    fn target(
        &mut self,
        device: &Device,
        wanted: &D3D11_TEXTURE2D_DESC,
    ) -> Result<&mut PlaneTexture> {
        let fits = |target: &PlaneTexture| target.fits(wanted);
        if !self.target.as_ref().is_some_and(fits) {
            self.target = None;
            self.target = Some(PlaneTexture::new(device, wanted)?);
        }
        self.target.as_mut().context("create a picture texture")
    }
}

fn is_on(texture: &ID3D11Texture2D, device: &Device) -> bool {
    let same = || -> windows::core::Result<bool> {
        // Only this interface is the same pointer every time.
        Ok(device_of(texture)?.cast::<IUnknown>()? == device.d3d.cast::<IUnknown>()?)
    };
    same().unwrap_or(false)
}
