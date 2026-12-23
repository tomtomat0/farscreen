//! What the tests ask of Windows, and tests of what only Windows has.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{FILETIME, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, ReleaseDC, SRCCOPY, StretchDIBits,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_BOTTOM, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_POPUP,
};
use windows::core::w;

use super::{NoiseWindow, frames, noise, pause, ramp, spec, start, started};
use crate::convert::{Converter, Memory};
use crate::feed::Uploader;
use crate::{
    CaptureTarget, CardPicture, Colors, FeedPicture, FrameFeed, Timestamp, VideoEngine, VideoError,
    adapters,
};

/// Processor time of this process.
pub(super) fn cpu() -> Duration {
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) }.unwrap();
    let ticks = |t: &FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
}

pub(super) fn main_screen() -> CaptureTarget {
    let adapters = adapters().unwrap();
    let monitor = adapters.iter().find_map(|adapter| adapter.monitors.first());
    CaptureTarget::Monitor(*monitor.expect("a screen"))
}

/// Whether it is the injected refusal.
pub(super) fn is_refusal(err: &VideoError) -> bool {
    err.hresult() == Some(windows::Win32::Foundation::E_ACCESSDENIED)
}

/// Opens the window of [`NoiseWindow`], tells its handle and paints until `running` ends.
pub(super) fn paint_noise(running: &AtomicBool, tell: &Sender<isize>) {
    unsafe {
        let (width, height) = NoiseWindow::SIZE;
        let class = w!("FarscreenNoiseWindow");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(noise_proc),
            lpszClassName: class,
            ..Default::default()
        });
        let window = CreateWindowExW(
            WS_EX_NOACTIVATE,
            class,
            w!("Farscreen test window"),
            WS_POPUP,
            100,
            100,
            width,
            height,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
        SetWindowPos(window, Some(HWND_BOTTOM), 100, 100, width, height, flags).unwrap();
        tell.send(window.0 as isize).unwrap();
        let mut seed = 1;
        while running.load(SeqCst) {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
            paint(window, &mut seed);
            let _ = DwmFlush();
        }
        let _ = DestroyWindow(window);
    }
}

unsafe extern "system" fn noise_proc(window: HWND, kind: u32, a: WPARAM, b: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(window, kind, a, b) }
}

unsafe fn paint(window: HWND, seed: &mut u32) {
    let (width, height) = NoiseWindow::SIZE;
    let (columns, rows, pixels) = noise(seed);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: columns,
            biHeight: -rows,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let bits = Some(pixels.as_ptr().cast());
    unsafe {
        let canvas = GetDC(Some(window));
        StretchDIBits(
            canvas,
            0,
            0,
            width,
            height,
            0,
            0,
            columns,
            rows,
            bits,
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        ReleaseDC(Some(window), canvas);
    }
}

#[test]
#[ignore = "needs a graphics card"]
fn one_encoder_serves_all_formats_and_the_next_pipeline() {
    let engine = VideoEngine::new();
    let mut spec = spec(None);
    let (pipeline, log) = start(&engine, spec.clone());
    for (fps, width, height) in [(60, 1280, 720), (30, 640, 360), (30, 1280, 720)] {
        spec.video.fps = fps;
        (spec.video.max_width, spec.video.max_height) = (width, height);
        let before = frames(&log).len();
        pipeline.configure(spec.video);
        pause(1000);
        let new = frames(&log).split_off(before);
        let first = new.iter().find(|unit| unit.key).unwrap();
        assert_eq!((first.width, first.height), (width, height));
        let info = first.config.as_ref().unwrap().info;
        assert_eq!((info.width, info.height), (width, height));
        assert!(new.len() as u32 + 8 > fps, "{} at {fps}", new.len());
        assert_eq!(new.iter().filter(|unit| unit.key).count(), 1);
    }
    pipeline.stop();

    // The next pipeline takes the encoder over, as long as its bitrate never changed.
    assert!(engine.holds_anything());
    let since = Instant::now();
    let (pipeline, log) = start(&engine, spec.clone());
    println!("the next one started within {:?}", since.elapsed());
    assert_eq!(started(&log), [true]);
    assert_eq!(pipeline.stats().restarts, 0);

    let before = frames(&log).len();
    for kbps in [3000, 5000, 7000, 4000, 8000] {
        spec.video.bitrate_kbps = kbps;
        pipeline.configure(spec.video);
        pause(200);
    }
    let keys = frames(&log)[before..].iter().filter(|f| f.key).count();
    assert_eq!(keys, 0, "key frames for small changes");
    // Far up and down again, as after a network problem. That needs a new encoder.
    let before = frames(&log).len();
    for kbps in [900, 20_000, 1000, 4000] {
        spec.video.bitrate_kbps = kbps;
        pipeline.configure(spec.video);
        pause(400);
    }
    let after = frames(&log).split_off(before);
    assert!(after.len() > 40, "{}", after.len());
    assert_eq!(after.iter().filter(|unit| unit.key).count(), 1);
    assert_eq!(started(&log), [true, true]);
    assert_eq!(pipeline.stats().restarts, 0);
    pipeline.stop();
    // Its bitrate changed, so it is of no use to the next one.
    assert!(!engine.holds_anything());
}

/// Upload and conversion on the graphics card leave the numbers of an NV12 picture as they are,
/// whether it comes from memory, from another device or from the device of the pipeline.
#[test]
#[ignore = "needs a graphics card"]
fn fed_pictures_reach_the_encoder_unchanged() {
    crate::mf::start_com().unwrap();
    let _runtime = crate::mf::Runtime::enter().unwrap();
    let engine = VideoEngine::new();
    let ours = engine.graphics_device().unwrap().0;
    let other = Arc::new(crate::d3d::Device::open(&adapters().unwrap()[0]).unwrap());
    let manager = crate::mf::device_manager(&ours).unwrap();
    let size = crate::geometry::Size::new(640, 360);
    let fps = 30;
    let mut converter =
        Converter::new(Arc::clone(&ours), &manager, size, fps, Memory::Cpu).unwrap();
    let mut uploader = Uploader::default();
    let source = ramp(640, 360, 64, 0);
    let expected = |row: usize, x: usize| source.data[row * source.stride as usize + x];

    let on_card = |device: &Arc<crate::d3d::Device>| {
        let planes = crate::planes::Planes {
            data: source.data.clone(),
            stride: source.stride as usize,
            size: crate::geometry::Size::new(640, source.rows),
            nv12: true,
        };
        let mut texture = crate::d3d::PlaneTexture::new(device, &planes.desc()).unwrap();
        texture.write(device, &planes).unwrap();
        let picture = CardPicture {
            texture: texture.texture.clone(),
            slice: 0,
            width: 640,
            height: 360,
            colors: Colors::default(),
            keep: None,
        };
        FeedPicture::on_card(Timestamp(7), picture).unwrap()
    };
    let memory = FeedPicture::nv12(Timestamp(7), ramp(640, 360, 64, 0)).unwrap();
    for (what, picture) in [
        ("memory", memory),
        ("another device", on_card(&other)),
        ("our device", on_card(&ours)),
    ] {
        let feed = FrameFeed::new();
        feed.push(picture);
        let fed = feed.latest().unwrap();
        let shown = uploader.show(&ours, &fed).unwrap();
        assert_eq!((shown.size, shown.time), (size, Timestamp(7)));
        let still = converter.convert(&shown, 0.0).unwrap().unwrap();
        let sample = still.stamp(0, Duration::from_millis(33)).unwrap();
        let data = unsafe {
            let buffer = sample.ConvertToContiguousBuffer().unwrap();
            let (mut start, mut length) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut start, None, Some(&mut length)).unwrap();
            let data = std::slice::from_raw_parts(start, length as usize).to_vec();
            buffer.Unlock().unwrap();
            data
        };
        let mut worst = 0;
        for row in 0..540 {
            // Chroma rows of the source begin after its two extra rows of brightness.
            let from = if row < 360 { row } else { row + 2 };
            for x in 0..640 {
                let off = data[row * 640 + x].abs_diff(expected(from, x));
                worst = worst.max(off);
            }
        }
        println!("{what}: largest difference {worst}");
        assert!(worst <= 2, "{what}: {worst}");
    }
}
