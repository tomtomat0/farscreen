//! Scales pictures and turns them into NV12 on the processor.
//!
//! Measured for a picture of 1920x1080 on one thread of a server processor: the loop here takes
//! 1.7 ms with AVX2 and 4.5 ms without, GStreamer's converter 4.0 ms. For scaling, GStreamer's is
//! used: from 2560x1440 it takes 6 ms and from 3840x2160 11 ms of processor time, if the colours are
//! converted afterwards. Scaling to NV12 in one go takes 14 ms.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use gstreamer as gst;
use gstreamer_video as gst_video;
use gstreamer_video::{VideoColorimetry, VideoFormat, VideoFrame, VideoFrameExt, VideoInfo};

use super::Memory;
use crate::capture::Picture;
use crate::clock::ticks;
use crate::device::{Device, Lease, Pool};
use crate::error::{Context, Result, VideoError};
use crate::feed::{Colors, Matrix, PixelFormat};
use crate::geometry::{Rect, Size, layout_inside};
use crate::media::DeviceManager;

/// Enough for the picture being repeated, the ones inside the encoder and one being drawn.
const MAX_BUFFERS: usize = 8;
/// From this many pixels on, scaling uses two threads.
const LARGE: u32 = 2560 * 1440;

/// One converted picture, which can be handed to the encoder again and again.
pub(crate) struct Still(Bytes);

impl Still {
    /// A buffer of this picture with its own time. The memory can be used again when the still
    /// and every such buffer are gone.
    pub fn stamp(&self, time: i64, duration: Duration) -> Result<gst::Buffer> {
        let mut buffer = gst::Buffer::from_slice(self.0.clone());
        let nanoseconds = |ticks: i64| gst::ClockTime::from_nseconds(ticks.max(0) as u64 * 100);
        let fields = buffer.get_mut().context("wrap a picture for the encoder")?;
        fields.set_pts(nanoseconds(time));
        fields.set_duration(nanoseconds(ticks(duration)));
        Ok(buffer)
    }
}

/// How NV12 pictures lie in memory, the same way in this program and for GStreamer.
pub(crate) fn nv12_info(size: Size, fps: u32) -> Result<VideoInfo> {
    VideoInfo::builder(VideoFormat::Nv12, size.width, size.height)
        .fps(gst::Fraction::new(fps.max(1) as i32, 1))
        .par(gst::Fraction::new(1, 1))
        .colorimetry(&colorimetry(Colors::default()))
        .chroma_site(gst_video::VideoChromaSite::MPEG2)
        .build()
        .context("describe the encoder's pictures")
}

pub(crate) struct Converter {
    info: VideoInfo,
    pool: Pool<Vec<u8>>,
    scaler: Option<Scaler>,
    output: Size,
}

/// What a scaler was made for.
#[derive(Clone, PartialEq, Eq)]
struct Job {
    format: PixelFormat,
    /// The part of the picture that is shown.
    size: Size,
    /// Rows in memory, which can be more.
    rows: u32,
    stride: usize,
    to: Size,
}

struct Scaler {
    job: Job,
    input: VideoInfo,
    converter: gst_video::VideoConverter,
    /// The picture in its new size, BGRA or NV12 like the source.
    scaled: Option<VideoFrame<gst_video::video_frame::Writable>>,
}

impl Converter {
    pub fn new(
        _: Arc<Device>,
        _: &DeviceManager,
        output: Size,
        fps: u32,
        _: Memory,
    ) -> Result<Self> {
        Ok(Self {
            info: nv12_info(output, fps)?,
            pool: Pool::new(MAX_BUFFERS),
            scaler: None,
            output,
        })
    }

    pub fn output(&self) -> Size {
        self.output
    }

    /// None when every buffer is still in use; trying again a moment later helps.
    pub fn convert(&mut self, picture: &Picture, underscan_percent: f64) -> Result<Option<Still>> {
        if picture.planes.data.len() < picture.planes.needed() {
            return Err(VideoError::BadPicture("it has too few bytes"));
        }
        let Some(mut buffer) = self.pool.take(|| Ok(vec![0; self.info.size()]))? else {
            return Ok(None);
        };
        let area = layout_inside(picture.size, self.output, underscan_percent);
        self.draw(picture, even(area, self.output), &mut buffer)?;
        Ok(Some(Still(Bytes::from_owner(buffer))))
    }

    fn draw(&mut self, picture: &Picture, area: Rect, buffer: &mut Lease<Vec<u8>>) -> Result<()> {
        let stride = self.info.stride()[0] as usize;
        let (luma, chroma) = buffer.split_at_mut(self.info.offset()[1]);
        let mut target = Target {
            luma,
            chroma,
            stride,
        };
        if (area.width, area.height) != (self.output.width, self.output.height) {
            target.blacken();
        }
        target.move_to(area);
        let to = Size::new(area.width, area.height);
        // An odd edge loses a pixel. That looks better than making the whole picture smaller.
        let fits = |from: u32, to: u32| from == to || from == to + 1;
        let same_size = fits(picture.size.width, to.width) && fits(picture.size.height, to.height);
        let planes = &picture.planes;
        match picture.format {
            PixelFormat::Bgra if same_size => {
                convert_bgra(&planes.data, planes.stride, to, target);
            }
            PixelFormat::Nv12(colors) if same_size && colors.matrix == Matrix::Bt709 => {
                let (luma, chroma) = planes.data.split_at(planes.stride * whole_rows(picture));
                target.copy(to, (luma, planes.stride), (chroma, planes.stride));
                if colors.full_range {
                    target.limit_range(to);
                }
            }
            format => {
                let scaled = self.scale(picture, to)?;
                match format {
                    PixelFormat::Bgra => {
                        let stride = scaled.plane_stride()[0] as usize;
                        let pixels = scaled.plane_data(0).context(SCALE)?;
                        convert_bgra(pixels, stride, to, target);
                    }
                    PixelFormat::Nv12(colors) => {
                        let strides = scaled.plane_stride();
                        let plane = |n: u32| -> Result<(&[u8], usize)> {
                            let data = scaled.plane_data(n).context(SCALE)?;
                            Ok((data, strides[n as usize] as usize))
                        };
                        target.copy(to, plane(0)?, plane(1)?);
                        if colors.full_range && colors.matrix == Matrix::Bt709 {
                            target.limit_range(to);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn scale(
        &mut self,
        picture: &Picture,
        to: Size,
    ) -> Result<&VideoFrame<gst_video::video_frame::Writable>> {
        let job = Job {
            format: picture.format,
            size: picture.size,
            rows: picture.planes.size.height,
            stride: picture.planes.stride,
            to,
        };
        if self.scaler.as_ref().is_none_or(|scaler| scaler.job != job) {
            self.scaler = None;
            self.scaler = Some(Scaler::new(job)?);
        }
        let scaler = self.scaler.as_mut().context(SCALE)?;
        scaler.run(&picture.planes.data)?;
        scaler.scaled.as_ref().context(SCALE)
    }
}

const SCALE: &str = "scale the picture";

impl Scaler {
    fn new(job: Job) -> Result<Self> {
        let Job { size, to, .. } = job;
        let stride = i32::try_from(job.stride).context(SCALE)?;
        let builder = |format, size: Size| VideoInfo::builder(format, size.width, size.height);
        let (input, output) = match job.format {
            PixelFormat::Bgra => (
                builder(VideoFormat::Bgrx, size)
                    .stride(&[stride])
                    .offset(&[0])
                    .build(),
                builder(VideoFormat::Bgrx, to).build(),
            ),
            PixelFormat::Nv12(colors) => (
                builder(VideoFormat::Nv12, size)
                    .stride(&[stride, stride])
                    .offset(&[0, job.stride * job.rows as usize])
                    .colorimetry(&colorimetry(colors))
                    .chroma_site(gst_video::VideoChromaSite::MPEG2)
                    .build(),
                builder(VideoFormat::Nv12, to)
                    .colorimetry(&colorimetry(Colors::default()))
                    .chroma_site(gst_video::VideoChromaSite::MPEG2)
                    .build(),
            ),
        };
        let (input, output) = (input.context(SCALE)?, output.context(SCALE)?);
        let mut config = gst_video::VideoConverterConfig::new();
        config.set_resampler_method(gst_video::VideoResamplerMethod::Linear);
        config.set_dither_method(gst_video::VideoDitherMethod::None);
        // The curves of BT.601 and BT.709 are the same but in name.
        config.set_gamma_mode(gst_video::VideoGammaMode::None);
        config.set_primaries_mode(gst_video::VideoPrimariesMode::None);
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let large = size.width.saturating_mul(size.height) >= LARGE;
        config.set_threads(if large && cores >= 4 { 2 } else { 1 });
        let converter =
            gst_video::VideoConverter::new(&input, &output, Some(config)).context(SCALE)?;
        let memory = gst::Buffer::with_size(output.size()).context(SCALE)?;
        let scaled = VideoFrame::from_buffer_writable(memory, &output);
        let scaled = scaled.ok().context(SCALE)?;
        Ok(Self {
            job,
            input,
            converter,
            scaled: Some(scaled),
        })
    }

    fn run(&mut self, data: &Bytes) -> Result<()> {
        // GStreamer wants the last row as long as the others.
        let missing = self.input.size().saturating_sub(data.len());
        let data = match missing {
            0 => data.clone(),
            _ => [data, &vec![0; missing][..]].concat().into(),
        };
        let frame = VideoFrame::from_buffer_readable(gst::Buffer::from_slice(data), &self.input);
        let frame = frame.ok().context(SCALE)?;
        let scaled = self.scaled.as_mut().context(SCALE)?;
        self.converter.frame(&frame, scaled);
        Ok(())
    }
}

/// Rows of brightness in the memory of an NV12 picture.
fn whole_rows(picture: &Picture) -> usize {
    picture.planes.size.height as usize
}

/// Colours are shared by two by two pixels, so everything begins and ends at even numbers.
fn even(area: Rect, output: Size) -> Rect {
    let side = |start: u32, length: u32, limit: u32| {
        let length = length.next_multiple_of(2).min(limit & !1).max(2);
        ((start & !1).min(limit.saturating_sub(length)), length)
    };
    let (x, width) = side(area.x, area.width, output.width);
    let (y, height) = side(area.y, area.height, output.height);
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn colorimetry(Colors { matrix, full_range }: Colors) -> VideoColorimetry {
    let range = match full_range {
        true => gst_video::VideoColorRange::Range0_255,
        false => gst_video::VideoColorRange::Range16_235,
    };
    let matrix = match matrix {
        Matrix::Bt601 => gst_video::VideoColorMatrix::Bt601,
        Matrix::Bt709 => gst_video::VideoColorMatrix::Bt709,
    };
    VideoColorimetry::new(
        range,
        matrix,
        gst_video::VideoTransferFunction::Bt709,
        gst_video::VideoColorPrimaries::Bt709,
    )
}

/// NV12 to write to, from the top left.
struct Target<'a> {
    luma: &'a mut [u8],
    chroma: &'a mut [u8],
    stride: usize,
}

impl Target<'_> {
    fn blacken(&mut self) {
        self.luma.fill(16);
        self.chroma.fill(128);
    }

    fn move_to(&mut self, area: Rect) {
        let (x, y) = (area.x as usize, area.y as usize);
        let luma = std::mem::take(&mut self.luma);
        self.luma = &mut luma[y * self.stride + x..];
        let chroma = std::mem::take(&mut self.chroma);
        self.chroma = &mut chroma[y / 2 * self.stride + x..];
    }

    /// `size` is even.
    fn copy(&mut self, size: Size, luma: (&[u8], usize), chroma: (&[u8], usize)) {
        let copy = |to: &mut [u8], (from, stride): (&[u8], usize), rows: u32| {
            let width = size.width as usize;
            let rows = to
                .chunks_mut(self.stride)
                .zip(from.chunks(stride))
                .take(rows as usize);
            rows.for_each(|(to, from)| to[..width].copy_from_slice(&from[..width]));
        };
        copy(self.luma, luma, size.height);
        copy(self.chroma, chroma, size.height / 2);
    }

    /// From full to limited range. GStreamer leaves that out where only the range differs.
    fn limit_range(&mut self, size: Size) {
        let width = size.width as usize;
        let table = |black: i32, steps: i32| -> [u8; 256] {
            std::array::from_fn(|n| {
                let doubled = (n as i32 - black) * steps * 2 + 255 * (2 * 16.max(black) + 1);
                (doubled / 510) as u8
            })
        };
        // Colours have their zero in the middle, brightness at the beginning.
        let (luma, chroma) = (table(0, 219), table(128, 224));
        let rows = size.height as usize;
        for row in self.luma.chunks_mut(self.stride).take(rows) {
            row[..width]
                .iter_mut()
                .for_each(|n| *n = luma[usize::from(*n)]);
        }
        for row in self.chroma.chunks_mut(self.stride).take(rows / 2) {
            row[..width]
                .iter_mut()
                .for_each(|n| *n = chroma[usize::from(*n)]);
        }
    }
}

/// Turns the top left `size`, which is even, into BT.709 with limited range.
fn convert_bgra(pixels: &[u8], stride: usize, size: Size, target: Target) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        /// The same code, for which the compiler may use wider registers.
        #[target_feature(enable = "avx2")]
        fn with_avx2(pixels: &[u8], stride: usize, size: Size, target: Target) {
            convert_rows(pixels, stride, size, target);
        }
        // SAFETY: the processor has it.
        return unsafe { with_avx2(pixels, stride, size, target) };
    }
    convert_rows(pixels, stride, size, target);
}

#[inline(always)]
fn convert_rows(pixels: &[u8], stride: usize, size: Size, target: Target) {
    let (width, length) = (size.width as usize, size.width as usize * 4);
    let mut sums = [(); 3].map(|()| vec![0i32; width + 1]);
    let luma = target.luma.chunks_mut(target.stride * 2);
    let chroma = target.chroma.chunks_mut(target.stride);
    let rows = luma.zip(chroma).take(size.height as usize / 2);
    for (y, (luma, chroma)) in rows.enumerate() {
        let upper = &pixels[2 * y * stride..][..length];
        let lower = &pixels[(2 * y + 1) * stride..][..length];
        let (first, second) = luma.split_at_mut(target.stride);
        convert_luma(upper, &mut first[..width]);
        convert_luma(lower, &mut second[..width]);
        convert_chroma(upper, lower, &mut sums, &mut chroma[..width]);
    }
}

#[inline(always)]
fn channels(pixel: &[u8; 4]) -> (i32, i32, i32) {
    let pixel = u32::from_le_bytes(*pixel);
    let channel = |shift: u32| (pixel >> shift & 0xff) as i32;
    (channel(0), channel(8), channel(16))
}

/// Factors are those of BT.709 for 219 and 224 steps, times 65536.
#[inline(always)]
fn convert_luma(pixels: &[u8], out: &mut [u8]) {
    for (pixel, out) in pixels.as_chunks::<4>().0.iter().zip(out) {
        let (blue, green, red) = channels(pixel);
        *out = ((red * 11966 + green * 40254 + blue * 4064 + (16 << 16) + 0x8000) >> 16) as u8;
    }
}

/// Colours belong to the left one of two pixels, so its neighbours count half.
#[inline(always)]
fn convert_chroma(upper: &[u8], lower: &[u8], sums: &mut [Vec<i32>; 3], out: &mut [u8]) {
    let [blues, greens, reds] = sums;
    let pixels = upper
        .as_chunks::<4>()
        .0
        .iter()
        .zip(lower.as_chunks::<4>().0);
    let own = blues[1..].iter_mut().zip(&mut greens[1..]);
    for ((upper, lower), ((blue, green), red)) in pixels.zip(own.zip(&mut reds[1..])) {
        let (upper, lower) = (channels(upper), channels(lower));
        *blue = upper.0 + lower.0;
        *green = upper.1 + lower.1;
        *red = upper.2 + lower.2;
    }
    // The first pixel has no left neighbour.
    for sums in [&mut *blues, &mut *greens, &mut *reds] {
        sums[0] = sums[1];
    }
    let sum = |sums: &[i32], n: usize| sums[2 * n] + 2 * sums[2 * n + 1] + sums[2 * n + 2];
    let width = out.len();
    let (blues, greens, reds) = (
        &blues[..width + 1],
        &greens[..width + 1],
        &reds[..width + 1],
    );
    for (n, out) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let (blue, green, red) = (sum(blues, n), sum(greens, n), sum(reds, n));
        // Eight pixels are in every sum, so the factors are an eighth of those above.
        let half = (128 << 16) + 0x8000;
        out[0] = ((3598 * blue - 2774 * green - 824 * red + half) >> 16) as u8;
        out[1] = ((3598 * red - 3268 * green - 330 * blue + half) >> 16) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Timestamp;
    use crate::device::adapter_of;
    use crate::media::{Runtime, device_manager};
    use crate::planes::Planes;

    fn converter(output: Size) -> (Converter, Arc<Device>) {
        let _runtime = Runtime::enter().unwrap();
        let device = Arc::new(Device::open(adapter_of(None, &[]).unwrap()).unwrap());
        let manager = device_manager(&device).unwrap();
        let made = Converter::new(Arc::clone(&device), &manager, output, 30, Memory::Cpu);
        (made.unwrap(), device)
    }

    /// Brightness and both colours at a pixel.
    fn at(converter: &Converter, still: &Still, x: usize, y: usize) -> [u8; 3] {
        let stride = converter.info.stride()[0] as usize;
        let chroma = converter.info.offset()[1] + y / 2 * stride + x / 2 * 2;
        [y * stride + x, chroma, chroma + 1].map(|n| still.0[n])
    }

    fn near(actual: [u8; 3], wanted: [u8; 3]) -> bool {
        actual.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) <= 1)
    }

    /// BGR and what BT.709 with limited range makes of it.
    const KNOWN: [([u8; 3], [u8; 3]); 7] = [
        ([0, 0, 0], [16, 128, 128]),
        ([255, 255, 255], [235, 128, 128]),
        ([128, 128, 128], [126, 128, 128]),
        ([0, 0, 255], [63, 102, 240]),
        ([0, 255, 0], [173, 42, 26]),
        ([255, 0, 0], [32, 240, 118]),
        ([0, 255, 255], [219, 16, 138]),
    ];

    fn plain(size: Size, [blue, green, red]: [u8; 3]) -> Vec<u8> {
        [blue, green, red, 0].repeat((size.width * size.height) as usize)
    }

    #[test]
    fn colours_are_those_of_bt709() {
        for from in [
            Size::new(128, 130),
            Size::new(300, 200),
            Size::new(257, 131),
        ] {
            let (mut converter, device) = converter(Size::new(128, 130));
            for (color, wanted) in KNOWN {
                let picture = Picture::from_pixels(&device, from, &plain(from, color)).unwrap();
                let still = converter.convert(&picture, 0.0).unwrap().unwrap();
                let middle = at(&converter, &still, 64, 65);
                assert!(near(middle, wanted), "{from:?} {color:?}: {middle:?}");
            }
        }
    }

    #[test]
    fn all_ways_to_convert_agree() {
        let size = Size::new(66, 6);
        let pixels: Vec<u8> = (0..size.width * size.height)
            .flat_map(|n| (n.wrapping_mul(2_654_435_761)).to_le_bytes())
            .collect();
        let convert = |way: fn(&[u8], usize, Size, Target)| {
            let (mut luma, mut chroma) = (vec![0; 70 * 6], vec![0; 70 * 3]);
            let target = Target {
                luma: &mut luma,
                chroma: &mut chroma,
                stride: 70,
            };
            way(&pixels, size.width as usize * 4, size, target);
            (luma, chroma)
        };
        assert!(convert(convert_bgra) == convert(convert_rows));
    }

    #[test]
    fn small_pictures_get_a_black_border() {
        let (mut converter, device) = converter(Size::new(128, 128));
        let size = Size::new(41, 40);
        let white = Picture::from_pixels(&device, size, &plain(size, [255; 3])).unwrap();
        let still = converter.convert(&white, 0.0).unwrap().unwrap();
        assert_eq!(at(&converter, &still, 64, 64), [235, 128, 128]);
        for (x, y) in [(20, 64), (108, 64), (64, 20), (64, 108), (0, 0), (127, 127)] {
            assert_eq!(at(&converter, &still, x, y), [16, 128, 128], "{x} {y}");
        }
    }

    #[test]
    fn areas_are_made_even() {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let output = Size::new(128, 128);
        assert_eq!(even(rect(43, 44, 41, 40), output), rect(42, 44, 42, 40));
        assert_eq!(even(rect(0, 0, 128, 128), output), rect(0, 0, 128, 128));
        assert_eq!(even(rect(0, 63, 128, 1), output), rect(0, 62, 128, 2));
        assert_eq!(even(rect(127, 0, 1, 127), output), rect(126, 0, 2, 128));
    }

    #[test]
    fn fed_pictures_keep_their_bytes_or_get_the_right_colours() {
        let size = Size::new(128, 128);
        let (mut converter, _) = converter(size);
        let fed = |colors, stride: usize, rows: u32, [luma, blue, red]: [u8; 3]| {
            let mut data = vec![luma; stride * rows as usize];
            data.extend([blue, red].repeat(stride * rows as usize / 4));
            let planes = Planes {
                data: data.into(),
                stride,
                size: Size::new(128, rows),
                nv12: true,
            };
            let stamps = (1, Timestamp(0), Timestamp(0));
            Picture::fed(planes, size, PixelFormat::Nv12(colors), stamps)
        };
        let same = fed(Colors::default(), 160, 136, [77, 88, 99]);
        let still = converter.convert(&same, 0.0).unwrap().unwrap();
        assert_eq!(at(&converter, &still, 127, 127), [77, 88, 99]);
        // Pure red in the other three kinds.
        let kinds = [
            (Matrix::Bt601, false, [81, 90, 240]),
            (Matrix::Bt601, true, [76, 85, 255]),
            (Matrix::Bt709, true, [54, 99, 255]),
        ];
        for (matrix, full_range, color) in kinds {
            let picture = fed(Colors { matrix, full_range }, 128, 128, color);
            let still = converter.convert(&picture, 0.0).unwrap().unwrap();
            let middle = at(&converter, &still, 64, 64);
            let far = middle
                .iter()
                .zip([63, 102, 240])
                .any(|(a, b)| a.abs_diff(b) > 2);
            assert!(!far, "{matrix:?} {full_range}: {middle:?}");
        }
    }

    /// Prints what the comment at the top says.
    #[test]
    #[ignore = "measures"]
    fn the_time_for_one_picture() {
        let output = Size::new(1920, 1080);
        for (width, height) in [(1920, 1080), (2560, 1440), (3840, 2160)] {
            let (mut converter, device) = converter(output);
            let size = Size::new(width, height);
            let pixels: Vec<u8> = (0..width * height)
                .flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes())
                .collect();
            let picture = Picture::from_pixels(&device, size, &pixels).unwrap();
            let since = std::time::Instant::now();
            for _ in 0..50 {
                converter.convert(&picture, 0.0).unwrap().unwrap();
            }
            println!("{size:?}: {:?}", since.elapsed() / 50);
        }
    }

    #[test]
    fn buffers_run_out_and_come_back() {
        let size = Size::new(128, 128);
        let (mut converter, device) = converter(size);
        let picture = Picture::black(&device, size).unwrap();
        let mut stills = Vec::new();
        while let Some(still) = converter.convert(&picture, 0.0).unwrap() {
            stills.push(still);
        }
        assert_eq!(stills.len(), MAX_BUFFERS);
        let buffer = stills
            .pop()
            .unwrap()
            .stamp(5, Duration::from_millis(1))
            .unwrap();
        assert_eq!(buffer.pts(), Some(gst::ClockTime::from_nseconds(500)));
        assert!(converter.convert(&picture, 0.0).unwrap().is_none());
        drop(buffer);
        assert!(converter.convert(&picture, 0.0).unwrap().is_some());
    }
}
