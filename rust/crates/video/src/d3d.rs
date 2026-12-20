//! Graphics adapters and the Direct3D 11 device that capture, scaling and encoding share.

use bytes::Bytes;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::{HMODULE, HWND, LUID};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAP_READ, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_GENERATE_MIPS,
    D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::core::Interface;

use crate::capture::CaptureTarget;
use crate::error::{Context, Result, VideoError};
use crate::geometry::Size;

/// Identifies a graphics adapter until the next restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AdapterId {
    pub low: u32,
    pub high: i32,
}

impl From<LUID> for AdapterId {
    fn from(luid: LUID) -> Self {
        Self {
            low: luid.LowPart,
            high: luid.HighPart,
        }
    }
}

impl AdapterId {
    pub(crate) fn bytes(self) -> [u8; 8] {
        let mut out = [0; 8];
        out[..4].copy_from_slice(&self.low.to_ne_bytes());
        out[4..].copy_from_slice(&self.high.to_ne_bytes());
        out
    }
}

#[derive(Debug, Clone)]
pub struct Adapter {
    pub id: AdapterId,
    pub name: String,
    /// Monitors (HMONITOR values) that this adapter drives.
    pub monitors: Vec<isize>,
    handle: IDXGIAdapter1,
}

/// Hardware adapters, the system's preferred one first.
pub fn adapters() -> Result<Vec<Adapter>> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("open the graphics adapter list")?;
    let mut found = Vec::new();
    for index in 0.. {
        let Ok(handle) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        let desc = unsafe { handle.GetDesc1() }.context("read a graphics adapter")?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let length = desc.Description.iter().position(|unit| *unit == 0);
        let monitors = (0..)
            .map_while(|output| unsafe { handle.EnumOutputs(output) }.ok())
            .filter_map(|output| unsafe { output.GetDesc() }.ok())
            .map(|output| output.Monitor.0 as isize)
            .collect();
        found.push(Adapter {
            id: desc.AdapterLuid.into(),
            name: String::from_utf16_lossy(&desc.Description[..length.unwrap_or(128)]),
            monitors,
            handle,
        });
    }
    Ok(found)
}

/// The adapter that shows the target. Capturing on it avoids copies between graphics cards.
pub(crate) fn adapter_of(target: Option<CaptureTarget>, adapters: &[Adapter]) -> Option<&Adapter> {
    let monitor = target.map(|target| match target {
        CaptureTarget::Monitor(handle) => handle,
        CaptureTarget::Window(handle) => {
            let window = HWND(handle as *mut _);
            unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) }.0 as isize
        }
    });
    adapters
        .iter()
        .find(|adapter| monitor.is_some_and(|monitor| adapter.monitors.contains(&monitor)))
        .or_else(|| adapters.iter().find(|adapter| !adapter.monitors.is_empty()))
        .or_else(|| adapters.first())
}

pub(crate) struct Device {
    pub adapter: AdapterId,
    pub d3d: ID3D11Device,
    pub context: ID3D11DeviceContext,
    /// The same device as Windows.Graphics.Capture wants it.
    pub winrt: IDirect3DDevice,
}

// The immediate context is the only part that is not free-threaded; multithread protection,
// switched on below, makes it so.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    pub fn open(adapter: &Adapter) -> Result<Self> {
        let (mut d3d, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                &adapter.handle,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                Some(&mut context),
            )
        }
        .context("open the graphics device")?;
        let d3d: ID3D11Device = d3d.context("open the graphics device")?;
        let context: ID3D11DeviceContext = context.context("open the graphics device")?;
        let protection: ID3D11Multithread = d3d
            .cast()
            .context("share the graphics device between threads")?;
        let _ = unsafe { protection.SetMultithreadProtected(true) };
        let dxgi: IDXGIDevice = d3d.cast().context("open the graphics device")?;
        let winrt = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|device| device.cast())
            .context("open the graphics device for capture")?;
        Ok(Self {
            adapter: adapter.id,
            d3d,
            context,
            winrt,
        })
    }

    /// True after a driver crash or update; everything made on the device is then useless.
    pub fn is_lost(&self) -> bool {
        unsafe { self.d3d.GetDeviceRemovedReason() }.is_err()
    }

    /// A BGRA texture that the video processor can read.
    pub fn bgra_texture(&self, size: Size, pixels: Option<&[u8]>) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            ..bgra_desc(size)
        };
        let data = pixels.map(|pixels| {
            assert_eq!(pixels.len(), size.width as usize * size.height as usize * 4);
            D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: size.width * 4,
                SysMemSlicePitch: 0,
            }
        });
        let mut texture = None;
        unsafe {
            self.d3d.CreateTexture2D(
                &desc,
                data.as_ref().map(std::ptr::from_ref),
                Some(&mut texture),
            )
        }
        .context("create a picture texture")?;
        texture.context("create a picture texture")
    }

    /// Copies the top left `size` of a BGRA texture into one of its own.
    pub fn copy_bgra(&self, source: &ID3D11Texture2D, size: Size) -> Result<ID3D11Texture2D> {
        let copy = self.bgra_texture(size, None)?;
        let area = whole(size);
        unsafe {
            self.context
                .CopySubresourceRegion(&copy, 0, 0, 0, 0, source, 0, Some(&area));
        }
        Ok(copy)
    }

    /// Like [`Device::read_bgra`], but halves the picture on the graphics card while it stays at
    /// least as large as `wanted`. Returns the pixels and their size.
    pub fn read_reduced(
        &self,
        source: &ID3D11Texture2D,
        size: Size,
        wanted: Size,
    ) -> Result<(Vec<u8>, Size)> {
        const WHAT: &str = "make a small picture";
        let ratio = (size.width / wanted.width.max(1)).min(size.height / wanted.height.max(1));
        let level = ratio.max(1).ilog2();
        let desc = D3D11_TEXTURE2D_DESC {
            MipLevels: level + 1,
            MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            ..bgra_desc(size)
        };
        let area = whole(size);
        let (mut texture, mut view) = (None, None);
        let reduced = unsafe {
            self.d3d
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .context(WHAT)?;
            let texture = texture.context(WHAT)?;
            self.d3d
                .CreateShaderResourceView(&texture, None, Some(&mut view))
                .context(WHAT)?;
            self.context
                .CopySubresourceRegion(&texture, 0, 0, 0, 0, source, 0, Some(&area));
            self.context.GenerateMips(&view.context(WHAT)?);
            texture
        };
        let size = Size::new(size.width >> level, size.height >> level);
        Ok((self.read(&reduced, level, size)?, size))
    }

    /// The top left `size` of a BGRA texture in ordinary memory, rows tightly packed.
    pub fn read_bgra(&self, source: &ID3D11Texture2D, size: Size) -> Result<Vec<u8>> {
        self.read(source, 0, size)
    }

    fn read(&self, source: &ID3D11Texture2D, level: u32, size: Size) -> Result<Vec<u8>> {
        const WHAT: &str = "read a picture back from the graphics card";
        let desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..bgra_desc(size)
        };
        let mut staging = None;
        unsafe { self.d3d.CreateTexture2D(&desc, None, Some(&mut staging)) }.context(WHAT)?;
        let staging = staging.context(WHAT)?;
        let area = whole(size);
        let row = size.width as usize * 4;
        let mut pixels = Vec::with_capacity(row * size.height as usize);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            let context = &self.context;
            context.CopySubresourceRegion(&staging, 0, 0, 0, 0, source, level, Some(&area));
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context(WHAT)?;
            for y in 0..size.height as usize {
                let start = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(start, row));
            }
            context.Unmap(&staging, 0);
        }
        Ok(pixels)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // Direct3D destroys objects lazily; without this, textures outlive their last reference.
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
    }
}

fn bgra_desc(size: Size) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: size.width,
        Height: size.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        ..Default::default()
    }
}

fn whole(size: Size) -> D3D11_BOX {
    D3D11_BOX {
        right: size.width,
        bottom: size.height,
        back: 1,
        ..Default::default()
    }
}

pub(crate) fn monitor_handle(raw: isize) -> HMONITOR {
    HMONITOR(raw as *mut _)
}

pub(crate) fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    desc
}

pub(crate) fn texture_size(texture: &ID3D11Texture2D) -> Size {
    let desc = texture_desc(texture);
    Size::new(desc.Width, desc.Height)
}

/// A whole texture in ordinary memory, either NV12 or BGRA.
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
    fn rows(size: Size, nv12: bool) -> (usize, usize) {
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

    /// Of a texture that can hold it.
    pub fn desc(&self) -> D3D11_TEXTURE2D_DESC {
        D3D11_TEXTURE2D_DESC {
            Format: match self.nv12 {
                true => DXGI_FORMAT_NV12,
                false => DXGI_FORMAT_B8G8R8A8_UNORM,
            },
            ..bgra_desc(self.size)
        }
    }
}

/// Reads a whole NV12 or BGRA texture. The context must have multithread protection.
pub(crate) fn read_planes(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    slice: u32,
) -> Result<Planes> {
    const WHAT: &str = "read a picture back from the graphics card";
    let desc = texture_desc(texture);
    let (size, nv12) = (
        Size::new(desc.Width, desc.Height),
        desc.Format == DXGI_FORMAT_NV12,
    );
    let staging = D3D11_TEXTURE2D_DESC {
        Format: desc.Format,
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..bgra_desc(size)
    };
    let mut copy = None;
    unsafe { device.CreateTexture2D(&staging, None, Some(&mut copy)) }.context(WHAT)?;
    let copy = copy.context(WHAT)?;
    let (length, rows) = Planes::rows(size, nv12);
    let mut data = Vec::with_capacity(length * rows);
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let source = slice * desc.MipLevels;
    unsafe {
        context.CopySubresourceRegion(&copy, 0, 0, 0, 0, texture, source, None);
        context
            .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context(WHAT)?;
        for row in 0..rows {
            let start = mapped
                .pData
                .cast::<u8>()
                .add(row * mapped.RowPitch as usize);
            data.extend_from_slice(std::slice::from_raw_parts(start, length));
        }
        context.Unmap(&copy, 0);
    }
    Ok(Planes {
        data: data.into(),
        stride: length,
        size,
        nv12,
    })
}

/// A texture for the video processor that is filled again and again.
pub(crate) struct PlaneTexture {
    pub texture: ID3D11Texture2D,
    desc: D3D11_TEXTURE2D_DESC,
    /// Made when something comes from ordinary memory.
    staging: Option<ID3D11Texture2D>,
}

impl PlaneTexture {
    /// Takes size and format from `like`.
    pub fn new(device: &Device, like: &D3D11_TEXTURE2D_DESC) -> Result<Self> {
        const WHAT: &str = "create a picture texture";
        let desc = D3D11_TEXTURE2D_DESC {
            Format: like.Format,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            ..bgra_desc(Size::new(like.Width, like.Height))
        };
        let mut texture = None;
        unsafe { device.d3d.CreateTexture2D(&desc, None, Some(&mut texture)) }.context(WHAT)?;
        Ok(Self {
            texture: texture.context(WHAT)?,
            desc,
            staging: None,
        })
    }

    pub fn fits(&self, like: &D3D11_TEXTURE2D_DESC) -> bool {
        (self.desc.Width, self.desc.Height, self.desc.Format)
            == (like.Width, like.Height, like.Format)
    }

    /// `source` has the same size and format and is on the same device.
    pub fn copy_from(&self, device: &Device, source: &ID3D11Texture2D, slice: u32) {
        let source_index = slice * texture_desc(source).MipLevels;
        unsafe {
            device.context.CopySubresourceRegion(
                &self.texture,
                0,
                0,
                0,
                0,
                source,
                source_index,
                None,
            );
        }
    }

    /// `planes` has the same size and format, and as many bytes as it needs.
    pub fn write(&mut self, device: &Device, planes: &Planes) -> Result<()> {
        const WHAT: &str = "bring a picture to the graphics card";
        if planes.data.len() < planes.needed() {
            return Err(VideoError::BadPicture("it has too few bytes"));
        }
        if self.staging.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                BindFlags: 0,
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..self.desc
            };
            let create = |out| unsafe { device.d3d.CreateTexture2D(&desc, None, Some(out)) };
            create(&mut self.staging).context(WHAT)?;
        }
        let staging = self.staging.as_ref().context(WHAT)?;
        let (length, rows) = Planes::rows(planes.size, planes.nv12);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            let context = &device.context;
            context
                .Map(staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .context(WHAT)?;
            for row in 0..rows {
                let from = &planes.data[row * planes.stride..][..length];
                mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize)
                    .copy_from_nonoverlapping(from.as_ptr(), length);
            }
            context.Unmap(staging, 0);
            context.CopySubresourceRegion(&self.texture, 0, 0, 0, 0, staging, 0, None);
        }
        Ok(())
    }
}
