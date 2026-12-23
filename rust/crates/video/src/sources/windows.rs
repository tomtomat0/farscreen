//! The monitors and windows that Windows knows.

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

use super::{DisplayInfo, SourceInfo, number_duplicates, stable_id};
use crate::capture::CaptureTarget;
use crate::geometry::Size;

pub(super) fn sources() -> Vec<SourceInfo> {
    let mut found = displays();
    found.extend(open_windows());
    found
}

pub(super) fn is_open(handle: isize) -> bool {
    unsafe { IsWindow(Some(HWND(handle as *mut _))) }.as_bool()
}

pub(super) fn is_minimised(handle: isize) -> bool {
    unsafe { IsIconic(HWND(handle as *mut _)) }.as_bool()
}

/// What the display configuration knows about a screen.
#[derive(Default, Clone)]
struct Monitor {
    label: String,
    path: String,
    internal: bool,
    is_virtual: bool,
}

pub(super) fn displays() -> Vec<SourceInfo> {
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
pub(super) fn is_monitor(target: CaptureTarget) -> bool {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    matches!(target, CaptureTarget::Monitor(raw)
        if unsafe { GetMonitorInfoW(crate::d3d::monitor_handle(raw), (&raw mut info).cast()) }.as_bool())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
