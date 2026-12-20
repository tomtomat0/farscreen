//! The screens and windows that can be captured, and small pictures of them.

use std::time::Duration;

use bytes::Bytes;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetWindow, GetWindowLongW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, MONITORINFOF_PRIMARY,
    WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PCWSTR};

use crate::capture::CaptureTarget;
use crate::clock::Timestamp;
use crate::d3d::{adapter_of, adapters};
use crate::error::{Context, Result};
use crate::geometry::{Size, output_size};
use crate::jpeg;
use crate::mf;
use crate::pipeline::VideoEngine;

/// Thumbnails fit into this.
const THUMBNAIL: Size = Size::new(320, 200);
const THUMBNAIL_QUALITY: f32 = 0.75;
/// Previews are never smaller than this, and their quality is that of the Electron version.
const MIN_PREVIEW_WIDTH: u32 = 64;
const PREVIEW_QUALITY: f32 = 0.7;
/// How long to wait for the one picture of a thumbnail.
const THUMBNAIL_WAIT: Duration = Duration::from_millis(1000);

/// Something that can be captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceInfo {
    /// `screen:<display id>` or `window:<HWND>`. See [`resolve`].
    pub id: String,
    /// What to show to people. Screens with the same name are numbered.
    pub name: String,
    /// What [`crate::PipelineSpec`] wants. The handle of a screen changes when screens are
    /// connected or rearranged, so keep `id` instead.
    pub target: CaptureTarget,
    /// None for windows.
    pub display: Option<DisplayInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    /// Stays with the monitor and the port it is plugged into, also after a restart.
    pub id: String,
    /// In physical pixels.
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    /// Made by a virtual display driver.
    pub is_virtual: bool,
}

/// All screens, the primary one first, then all windows from front to back. Takes a few
/// milliseconds.
///
/// Left out are the windows of this process, minimised ones (Windows has no picture of them), and
/// everything that does not appear in the taskbar.
pub fn sources() -> Vec<SourceInfo> {
    let mut found = displays();
    found.extend(open_windows());
    found
}

/// Finds what a [`SourceInfo::id`] stands for now; None if the screen is gone or the window
/// closed.
pub fn resolve(id: &str) -> Option<CaptureTarget> {
    if let Some(handle) = id.strip_prefix("window:") {
        let handle: isize = handle.parse().ok()?;
        let open = unsafe { IsWindow(Some(HWND(handle as *mut _))) }.as_bool();
        return open.then_some(CaptureTarget::Window(handle));
    }
    let found = displays().into_iter().find(|source| source.id == id);
    found.map(|source| source.target)
}

/// A JPEG of what a running capture shows.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub jpeg: Bytes,
    pub width: u32,
    pub height: u32,
    /// Identifies the picture, see [`VideoEngine::snapshot`].
    pub picture: u64,
}

impl VideoEngine {
    /// The newest picture of a pipeline that captures `target`, as a JPEG at most `max_width`
    /// wide, for previews. Never starts a capture: None when none runs, and when the newest
    /// picture is `known`, so that a still screen costs nothing. Takes a few milliseconds.
    pub fn snapshot(
        &self,
        target: CaptureTarget,
        max_width: u32,
        known: Option<u64>,
    ) -> Result<Option<Snapshot>> {
        let Some(capture) = self.running_captures(target).into_iter().next() else {
            return Ok(None);
        };
        let Some(picture) = capture.latest() else {
            return Ok(None);
        };
        if Some(picture.id) == known {
            return Ok(None);
        }
        mf::start_com()?;
        let max = Size::new(max_width.max(MIN_PREVIEW_WIDTH), u32::MAX);
        let size = output_size(picture.size, max);
        let device = capture.device();
        let read = device.read_reduced(&picture.texture, picture.size, size);
        let id = picture.id;
        // The capture has only a few buffers.
        drop(picture);
        let (pixels, from) = read?;
        let jpeg = jpeg::encode(&pixels, from, size, PREVIEW_QUALITY)?;
        Ok(Some(Snapshot {
            jpeg,
            width: size.width,
            height: size.height,
            picture: id,
        }))
    }

    /// A JPEG of at most 320x200 pixels of what a source shows now. None for a source without a
    /// picture, like a minimised window. The same picture gives the same bytes.
    ///
    /// Blocks for about 100 ms, up to a second. If the source is being captured already, that
    /// capture is used. Before Windows 11, a yellow frame appears around the source for a moment.
    pub fn thumbnail(&self, target: CaptureTarget) -> Result<Option<Bytes>> {
        if let CaptureTarget::Window(handle) = target
            && unsafe { IsIconic(HWND(handle as *mut _)) }.as_bool()
        {
            return Ok(None);
        }
        mf::start_com()?;
        let adapters = adapters()?;
        let adapter = adapter_of(Some(target), &adapters).context("find the graphics card")?;
        let device = self.device(adapter)?;
        let share = self.capture(&device, target)?.subscribe(None, 1);
        let start = Timestamp::now();
        let picture = loop {
            if let Some(picture) = share.capture.latest() {
                break picture;
            }
            if Timestamp::now().since(start) > THUMBNAIL_WAIT || share.capture.is_closed() {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let size = output_size(picture.size, THUMBNAIL);
        let (pixels, from) = device.read_reduced(&picture.texture, picture.size, size)?;
        drop(picture);
        jpeg::encode(&pixels, from, size, THUMBNAIL_QUALITY).map(Some)
    }
}

/// What the display configuration knows about a screen.
#[derive(Default, Clone)]
struct Monitor {
    label: String,
    path: String,
    internal: bool,
    is_virtual: bool,
}

fn displays() -> Vec<SourceInfo> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    let _ = unsafe {
        let list = LPARAM(&raw mut handles as isize);
        EnumDisplayMonitors(None, None, Some(add_monitor), list)
    };
    let known = monitors();
    let mut found = Vec::new();
    for (index, handle) in handles.into_iter().enumerate() {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !unsafe { GetMonitorInfoW(handle, (&raw mut info).cast()) }.as_bool() {
            continue; // disconnected meanwhile
        }
        let device = text(&info.szDevice);
        let monitor = known.iter().find(|(name, _)| *name == device);
        let monitor = monitor.map(|(_, monitor)| monitor.clone());
        let monitor = monitor.unwrap_or_default();
        let path = if monitor.path.is_empty() {
            &device
        } else {
            &monitor.path
        };
        let display = stable_id(path);
        let size = resolution(&info);
        found.push(SourceInfo {
            id: format!("screen:{display}"),
            name: match (monitor.internal, monitor.label.trim()) {
                // Laptop panels only report a part number.
                (true, _) => "Built-in display".to_owned(),
                (false, "") => format!("Screen {}", index + 1),
                (false, label) => label.to_owned(),
            },
            target: CaptureTarget::Monitor(handle.0 as isize),
            display: Some(DisplayInfo {
                id: display,
                width: size.width,
                height: size.height,
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                is_virtual: monitor.is_virtual,
            }),
        });
    }
    found.sort_by_key(|source| !source.display.as_ref().is_some_and(|d| d.primary));
    number_duplicates(&mut found);
    found
}

unsafe extern "system" fn add_monitor(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    list: LPARAM,
) -> BOOL {
    let list = unsafe { &mut *(list.0 as *mut Vec<HMONITOR>) };
    list.push(monitor);
    true.into()
}

/// The rectangle of a monitor is scaled for programs that are not aware of its DPI; the display
/// mode is not.
fn resolution(info: &MONITORINFOEXW) -> Size {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let name = PCWSTR(info.szDevice.as_ptr());
    if unsafe { EnumDisplaySettingsW(name, ENUM_CURRENT_SETTINGS, &mut mode) }.as_bool() {
        return Size::new(mode.dmPelsWidth, mode.dmPelsHeight);
    }
    let area = info.monitorInfo.rcMonitor;
    let side = |from: i32, to: i32| (to - from).max(0) as u32;
    Size::new(side(area.left, area.right), side(area.top, area.bottom))
}

/// Active monitors with the GDI device name that leads to their handle. Of mirrored monitors,
/// which share one, the first counts.
fn monitors() -> Vec<(String, Monitor)> {
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    // The number can grow between the two calls.
    for _ in 0..3 {
        let (mut path_count, mut mode_count) = (0, 0);
        let sizes = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if sizes.is_err() {
            return Vec::new();
        }
        paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let result = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if result == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        paths.truncate(if result.is_ok() {
            path_count as usize
        } else {
            0
        });
        break;
    }
    paths.iter().filter_map(monitor).collect()
}

fn monitor(path: &DISPLAYCONFIG_PATH_INFO) -> Option<(String, Monitor)> {
    let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };
    // Both structures begin with the header.
    let (first, second) = unsafe {
        (
            DisplayConfigGetDeviceInfo((&raw mut source).cast()),
            DisplayConfigGetDeviceInfo((&raw mut target).cast()),
        )
    };
    if first != 0 {
        return None;
    }
    let mut monitor = Monitor::default();
    if second == 0 {
        let technology = target.outputTechnology;
        monitor.label = text(&target.monitorFriendlyDeviceName);
        monitor.path = text(&target.monitorDevicePath);
        monitor.internal = [
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED,
        ]
        .contains(&technology);
        monitor.is_virtual = technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
            || is_virtual(&monitor.label, &monitor.path);
    }
    Some((text(&source.viewGdiDeviceName), monitor))
}

/// Whether a monitor belongs to one of the known virtual display drivers, by its name or by the
/// hardware id in its device path.
fn is_virtual(label: &str, path: &str) -> bool {
    const LABELS: [&str; 5] = [
        "vdd by mtt",
        "parsecvda",
        "sudomakervdd",
        "iddsampledriver",
        "virtual display",
    ];
    const HARDWARE: [&str; 3] = ["mtt1337", "smkd1ce", "psccdd0"];
    let label = label.trim().to_ascii_lowercase();
    let path = path.to_ascii_lowercase();
    let word_ends = |rest: &str| !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
    LABELS
        .iter()
        .any(|known| label.strip_prefix(known).is_some_and(word_ends))
        || HARDWARE.iter().any(|known| path.contains(known))
}

/// 64-bit FNV-1a. Device paths are long and full of characters that do not belong in an address.
fn stable_id(path: &str) -> String {
    let hash = path
        .bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}")
}

/// Two identical monitors share a name; tell them apart.
fn number_duplicates(sources: &mut [SourceInfo]) {
    let names: Vec<String> = sources.iter().map(|source| source.name.clone()).collect();
    for (index, source) in sources.iter_mut().enumerate() {
        let name = &names[index];
        if names.iter().filter(|other| *other == name).count() > 1 {
            let before = names[..index].iter().filter(|other| *other == name).count();
            source.name = format!("{name} ({})", before + 1);
        }
    }
}

fn open_windows() -> Vec<SourceInfo> {
    let mut handles: Vec<HWND> = Vec::new();
    let result = unsafe {
        let list = LPARAM(&raw mut handles as isize);
        EnumWindows(Some(add_window), list)
    };
    if let Err(err) = result {
        tracing::warn!(%err, "the list of windows may be incomplete");
    }
    handles.into_iter().filter_map(window).collect()
}

unsafe extern "system" fn add_window(window: HWND, list: LPARAM) -> BOOL {
    let list = unsafe { &mut *(list.0 as *mut Vec<HWND>) };
    list.push(window);
    true.into()
}

/// None if people would not call it a window. Asks nothing of the window's own program, which may
/// not be responding.
fn window(handle: HWND) -> Option<SourceInfo> {
    unsafe {
        if !IsWindowVisible(handle).as_bool() || IsIconic(handle).as_bool() {
            return None;
        }
        let mut process = 0;
        GetWindowThreadProcessId(handle, Some(&mut process));
        if process == std::process::id() {
            return None;
        }
        let style = GetWindowLongW(handle, GWL_EXSTYLE) as u32;
        let owned = GetWindow(handle, GW_OWNER).is_ok_and(|owner| !owner.is_invalid());
        let in_taskbar = style & WS_EX_APPWINDOW.0 != 0;
        if !in_taskbar && (owned || style & WS_EX_TOOLWINDOW.0 != 0) {
            return None;
        }
        // On another virtual desktop, or a store app that sleeps in the background.
        let mut cloaked = 0u32;
        let asked = DwmGetWindowAttribute(
            handle,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of_val(&cloaked) as u32,
        );
        if asked.is_ok() && cloaked != 0 {
            return None;
        }
        let mut buffer = [0; 256];
        let length = GetClassNameW(handle, &mut buffer).max(0) as usize;
        if is_shell(&String::from_utf16_lossy(&buffer[..length])) {
            return None;
        }
        let mut buffer = [0; 512];
        let length = GetWindowTextW(handle, &mut buffer).max(0) as usize;
        let title = String::from_utf16_lossy(&buffer[..length]);
        let title = title.trim();
        (!title.is_empty()).then(|| SourceInfo {
            id: format!("window:{}", handle.0 as isize),
            name: title.to_owned(),
            target: CaptureTarget::Window(handle.0 as isize),
            display: None,
        })
    }
}

/// The desktop, the taskbar and other parts of Windows itself.
fn is_shell(class: &str) -> bool {
    const SHELL: [&str; 6] = [
        "Progman",
        "WorkerW",
        "Button",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "Windows.UI.Core.CoreWindow",
    ];
    SHELL.contains(&class)
}

fn text(units: &[u16]) -> String {
    let length = units.iter().position(|unit| *unit == 0);
    String::from_utf16_lossy(&units[..length.unwrap_or(units.len())])
}

/// Whether the handle still belongs to a monitor. For tests of [`resolve`].
#[cfg(test)]
fn is_monitor(target: CaptureTarget) -> bool {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    matches!(target, CaptureTarget::Monitor(raw)
        if unsafe { GetMonitorInfoW(crate::d3d::monitor_handle(raw), (&raw mut info).cast()) }.as_bool())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str) -> SourceInfo {
        SourceInfo {
            id: String::new(),
            name: name.to_owned(),
            target: CaptureTarget::Monitor(0),
            display: None,
        }
    }

    #[test]
    fn equal_names_are_numbered() {
        let mut list = ["LG", "Dell", "LG"].map(named);
        number_duplicates(&mut list);
        assert_eq!(list.map(|s| s.name), ["LG (1)", "Dell", "LG (2)"]);
    }

    #[test]
    fn virtual_monitors_are_recognised() {
        assert!(is_virtual("VDD by MTT", ""));
        assert!(is_virtual("Virtual Display 2", ""));
        assert!(is_virtual(
            "",
            r"\\?\DISPLAY#MTT1337#5&1234&0&UID256#{e6f07b5f}"
        ));
        assert!(!is_virtual("Virtual Displayer", ""));
        assert!(!is_virtual(
            "DELL U2720Q",
            r"\\?\DISPLAY#DEL41A8#5&1234&0&UID4352"
        ));
    }

    #[test]
    fn ids_stay_the_same() {
        assert_eq!(stable_id(""), "cbf29ce484222325");
        assert_eq!(stable_id("a"), "af63dc4c8601ec8c");
        assert_eq!(stable_id("DISPLAY#X"), stable_id("display#x"));
    }

    /// Prints nothing about the windows: they are somebody's.
    #[test]
    fn the_list_is_consistent() {
        let all = sources();
        for source in &all {
            assert!(!source.name.is_empty());
            let target = resolve(&source.id);
            match source.target {
                CaptureTarget::Monitor(_) => {
                    let display = source.display.as_ref().unwrap();
                    assert!(is_monitor(source.target) && display.width > 0);
                    assert_eq!(source.id, format!("screen:{}", display.id));
                    assert_eq!(target, Some(source.target));
                }
                // It may have been closed by now.
                CaptureTarget::Window(_) => assert!(target.is_none_or(|t| t == source.target)),
            }
        }
        let primary = |s: &SourceInfo| s.display.as_ref().is_some_and(|d| d.primary);
        assert!(all.iter().skip(1).all(|source| !primary(source)));
        assert_eq!(resolve("window:1"), None);
        assert_eq!(resolve("screen:0"), None);
        assert_eq!(resolve("nonsense"), None);
    }
}
