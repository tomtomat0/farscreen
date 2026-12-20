//! Scales pictures and turns them into NV12 on the graphics card.

use std::mem::ManuallyDrop;
use std::sync::Arc;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_TEX2D_ARRAY_VPOV, D3D11_TEX2D_VPIV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2DARRAY, ID3D11Texture2D,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_TYPE,
    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFSample, IMFVideoSampleAllocatorEx,
    MF_E_SAMPLEALLOCATOR_EMPTY, MF_SA_D3D11_BINDFLAGS, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateVideoSampleAllocatorEx,
};
use windows::core::{GUID, Interface};

use crate::capture::Picture;
use crate::clock::ticks;
use crate::d3d::{Device, texture_size};
use crate::error::{Context, Result};
use crate::feed::{Colors, Matrix, PixelFormat};
use crate::geometry::{Size, layout_inside};
use crate::mf::{create_attributes, nv12_type};

/// Enough for the picture being repeated, the ones inside the encoder and one being drawn.
const MAX_TEXTURES: u32 = 8;
/// Private attribute that ties a stamped sample to the texture it shows.
const KEEP_ALIVE: GUID = GUID::from_u128(0x5c1a7f0e_3b52_4d55_9a6e_2f0d41c7b861);

/// One converted picture, which can be handed to the encoder again and again.
pub(crate) struct Still(IMFSample);

impl Still {
    /// A sample of this picture with its own time. The texture returns to the allocator when the
    /// still and every stamped sample are gone.
    pub fn stamp(&self, time: i64, duration: std::time::Duration) -> Result<IMFSample> {
        let stamped = || -> windows::core::Result<IMFSample> {
            unsafe {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&self.0.GetBufferByIndex(0)?)?;
                sample.SetUnknown(&KEEP_ALIVE, &self.0)?;
                sample.SetSampleTime(time)?;
                sample.SetSampleDuration(ticks(duration))?;
                Ok(sample)
            }
        };
        stamped().context("wrap a picture for the encoder")
    }
}

/// Where converted pictures must end up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Memory {
    Gpu,
    /// For the software encoder.
    Cpu,
}

pub(crate) struct Converter {
    device: Arc<Device>,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    allocator: IMFVideoSampleAllocatorEx,
    scaler: Option<Scaler>,
    staging: Option<ID3D11Texture2D>,
    output: Size,
    memory: Memory,
}

struct Scaler {
    input: Size,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Converter {
    pub fn new(
        device: Arc<Device>,
        manager: &IMFDXGIDeviceManager,
        output: Size,
        fps: u32,
        memory: Memory,
    ) -> Result<Self> {
        let video_device = device.d3d.cast().context("open the video processor")?;
        let video_context = device.context.cast().context("open the video processor")?;
        let allocator = || -> windows::core::Result<IMFVideoSampleAllocatorEx> {
            unsafe {
                let mut raw = std::ptr::null_mut();
                MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
                let allocator = IMFVideoSampleAllocatorEx::from_raw(raw);
                allocator.SetDirectXManager(manager)?;
                let attributes = create_attributes()?;
                let mut binding = D3D11_BIND_RENDER_TARGET;
                if memory == Memory::Gpu {
                    binding |= D3D11_BIND_VIDEO_ENCODER;
                }
                attributes.SetUINT32(&MF_SA_D3D11_BINDFLAGS, binding.0 as u32)?;
                allocator.InitializeSampleAllocatorEx(
                    2,
                    MAX_TEXTURES,
                    &attributes,
                    &nv12_type(output, fps)?,
                )?;
                Ok(allocator)
            }
        };
        Ok(Self {
            video_device,
            video_context,
            allocator: allocator().context("create the encoder's textures")?,
            scaler: None,
            staging: None,
            device,
            output,
            memory,
        })
    }

    pub fn output(&self) -> Size {
        self.output
    }

    /// None when every texture is still in use; trying again a moment later helps.
    pub fn convert(&mut self, picture: &Picture, underscan_percent: f64) -> Result<Option<Still>> {
        let sample = match unsafe { self.allocator.AllocateSample() } {
            Ok(sample) => sample,
            Err(err) if err.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(None),
            Err(err) => return Err(err).context("get a texture for the encoder"),
        };
        let (texture, slice) = sample_texture(&sample).context("get a texture for the encoder")?;
        self.draw(picture, &texture, slice, underscan_percent)?;
        Ok(Some(Still(match self.memory {
            Memory::Gpu => sample,
            Memory::Cpu => self.read_back(&texture, slice)?,
        })))
    }

    fn draw(
        &mut self,
        picture: &Picture,
        target: &ID3D11Texture2D,
        slice: u32,
        underscan_percent: f64,
    ) -> Result<()> {
        let input = texture_size(&picture.texture);
        if self
            .scaler
            .as_ref()
            .is_none_or(|scaler| scaler.input != input)
        {
            self.scaler = Some(self.create_scaler(input)?);
        }
        let scaler = self.scaler.as_ref().context("set up scaling")?;
        let context = &self.video_context;

        let mut input_view = None;
        let mut output_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                &picture.texture,
                &scaler.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV::default(),
                    },
                },
                Some(&mut input_view),
            )
        }
        .context("read the captured picture")?;
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                target,
                &scaler.enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                            MipSlice: 0,
                            FirstArraySlice: slice,
                            ArraySize: 1,
                        },
                    },
                },
                Some(&mut output_view),
            )
        }
        .context("write the scaled picture")?;
        let output_view = output_view.context("write the scaled picture")?;

        let area = layout_inside(picture.size, self.output, underscan_percent);
        let from = rect(0, 0, picture.size.width, picture.size.height);
        let to = rect(area.x, area.y, area.width, area.height);
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(input_view),
            ..Default::default()
        };
        let drawn = unsafe {
            context.VideoProcessorSetStreamColorSpace1(
                &scaler.processor,
                0,
                color_space(picture.format),
            );
            context.VideoProcessorSetStreamSourceRect(&scaler.processor, 0, true, Some(&from));
            context.VideoProcessorSetStreamDestRect(&scaler.processor, 0, true, Some(&to));
            let streams = std::slice::from_ref(&stream);
            let drawn = context.VideoProcessorBlt(&scaler.processor, &output_view, 0, streams);
            ManuallyDrop::drop(&mut stream.pInputSurface);
            drawn
        };
        drawn.context("scale the picture")
    }

    fn create_scaler(&self, input: Size) -> Result<Scaler> {
        // Only a hint for the driver; timing is ours.
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.width,
            InputHeight: input.height,
            OutputFrameRate: rate,
            OutputWidth: self.output.width,
            OutputHeight: self.output.height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe { self.video_device.CreateVideoProcessorEnumerator(&desc) }
            .context("set up scaling")?;
        let processor = unsafe { self.video_device.CreateVideoProcessor(&enumerator, 0) }
            .context("set up scaling")?;
        let black = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    A: 1.0,
                    ..Default::default()
                },
            },
        };
        let context = &self.video_context;
        unsafe {
            // No vendor "enhancements": the picture must look like the screen.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            context.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
        }
        Ok(Scaler {
            input,
            enumerator,
            processor,
        })
    }

    /// Copies a converted picture into ordinary memory, rows tightly packed.
    fn read_back(&mut self, texture: &ID3D11Texture2D, slice: u32) -> Result<IMFSample> {
        const WHAT: &str = "read a picture back from the graphics card";
        let (width, height) = (self.output.width as usize, self.output.height as usize);
        if self.staging.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.output.width,
                Height: self.output.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let create = |out| unsafe { self.device.d3d.CreateTexture2D(&desc, None, Some(out)) };
            create(&mut self.staging).context(WHAT)?;
        }
        let staging = self.staging.as_ref().context(WHAT)?;
        let context = &self.device.context;
        let length = width * height * 3 / 2;
        let buffer = unsafe { MFCreateMemoryBuffer(length as u32) }.context(WHAT)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            context.CopySubresourceRegion(staging, 0, 0, 0, 0, texture, slice, None);
            context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context(WHAT)?;
            let mut target = std::ptr::null_mut();
            let locked = buffer.Lock(&mut target, None, None);
            if locked.is_ok() {
                // NV12: all luma rows, then half as many rows of interleaved chroma, same pitch.
                for row in 0..height * 3 / 2 {
                    let source = mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize);
                    target
                        .add(row * width)
                        .copy_from_nonoverlapping(source, width);
                }
                let _ = buffer.Unlock();
            }
            context.Unmap(staging, 0);
            locked.context(WHAT)?;
            buffer.SetCurrentLength(length as u32).context(WHAT)?;
            let sample = MFCreateSample().context(WHAT)?;
            sample.AddBuffer(&buffer).context(WHAT)?;
            Ok(sample)
        }
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        let _ = unsafe { self.allocator.UninitializeSampleAllocator() };
    }
}

fn sample_texture(sample: &IMFSample) -> windows::core::Result<(ID3D11Texture2D, u32)> {
    unsafe {
        let buffer: IMFMediaBuffer = sample.GetBufferByIndex(0)?;
        // The allocator leaves the length at zero, which encoders read as an empty picture.
        buffer.SetCurrentLength(buffer.GetMaxLength()?)?;
        let dxgi: IMFDXGIBuffer = buffer.cast()?;
        let mut raw = std::ptr::null_mut();
        dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
        Ok((ID3D11Texture2D::from_raw(raw), dxgi.GetSubresourceIndex()?))
    }
}

fn color_space(format: PixelFormat) -> DXGI_COLOR_SPACE_TYPE {
    let PixelFormat::Nv12(Colors { matrix, full_range }) = format else {
        return DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
    };
    match (matrix, full_range) {
        (Matrix::Bt601, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
        (Matrix::Bt601, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
        (Matrix::Bt709, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        (Matrix::Bt709, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
    }
}

fn rect(x: u32, y: u32, width: u32, height: u32) -> RECT {
    RECT {
        left: x as i32,
        top: y as i32,
        right: (x + width) as i32,
        bottom: (y + height) as i32,
    }
}
