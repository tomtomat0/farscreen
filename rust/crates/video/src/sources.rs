//! The screens and windows that can be captured, and small pictures of them.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use crate::capture::{CaptureTarget, Picture};
use crate::clock::Timestamp;
use crate::device::{Device, adapter_of, adapters};
use crate::error::{Context, Result};
use crate::geometry::{Size, output_size};
use crate::jpeg;
use crate::pipeline::VideoEngine;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use self::linux as system;
#[cfg(windows)]
use self::windows as system;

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
    /// `screen:<display id>` or `window:<HWND or XID>`. See [`resolve`].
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
    /// In physical pixels. 0 for both where only the desktop knows what will be shown.
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    /// Made by a virtual display driver.
    pub is_virtual: bool,
}

/// All screens, the primary one first, then all windows from front to back. Takes a few
/// milliseconds.
///
/// Left out are the windows of this process, minimised ones (the system has no picture of them),
/// and everything that does not appear in the taskbar.
///
/// Where Wayland shows the windows on Linux, programs do not get to know them. The list has then
/// up to three entries that count as screens: what was chosen last in the desktop's dialog, the
/// dialog itself, and a further monitor that the desktop makes. Making the list opens no dialog;
/// starting a pipeline may. It is empty until the desktop has said what it offers, for which the
/// first call waits for a third of a second.
pub fn sources() -> Vec<SourceInfo> {
    system::sources()
}

/// Finds what a [`SourceInfo::id`] stands for now; None if the screen is gone or the window
/// closed. On Linux, an X server that is busy with something else is not waited for: after a third of a
/// second this answers what the id stood for last, and a capture of it tells the rest.
pub fn resolve(id: &str) -> Option<CaptureTarget> {
    #[cfg(target_os = "linux")]
    return system::resolve(id);
    #[cfg(windows)]
    find(id)
}

fn find(id: &str) -> Option<CaptureTarget> {
    if let Some(handle) = id.strip_prefix("window:") {
        let handle: isize = handle.parse().ok()?;
        return system::is_open(handle).then_some(CaptureTarget::Window(handle));
    }
    let found = system::displays()
        .into_iter()
        .find(|source| source.id == id);
    found.map(|source| source.target)
}

/// Whether [`VideoEngine::thumbnail`] of this window makes its program draw it again: it is
/// covered, and no compositor keeps its picture. Too much for something that repeats.
#[cfg(target_os = "linux")]
pub fn needs_repaint(target: CaptureTarget) -> bool {
    matches!(target, CaptureTarget::Window(handle) if system::needs_repaint(handle))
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
        #[cfg(windows)]
        crate::mf::start_com()?;
        let max = Size::new(max_width.max(MIN_PREVIEW_WIDTH), u32::MAX);
        let size = output_size(picture.size, max);
        let read = picture.read_reduced(capture.device(), size);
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
    /// capture is used; one that needs the desktop's dialog is never started for this. Before
    /// Windows 11, a yellow frame appears around the source for a moment.
    pub fn thumbnail(&self, target: CaptureTarget) -> Result<Option<Bytes>> {
        if let CaptureTarget::Window(handle) = target
            && system::is_minimised(handle)
        {
            return Ok(None);
        }
        // A thumbnail is no reason to open a dialog.
        #[cfg(target_os = "linux")]
        if target.choice().is_some() {
            let running = self.running_captures(target).into_iter().next();
            let Some(capture) = running else {
                return Ok(None);
            };
            let picture = capture.latest();
            return picture
                .map(|picture| thumbnail_of(picture, capture.device()))
                .transpose();
        }
        #[cfg(windows)]
        crate::mf::start_com()?;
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
        thumbnail_of(picture, &device).map(Some)
    }
}

fn thumbnail_of(picture: Arc<Picture>, device: &Device) -> Result<Bytes> {
    let size = output_size(picture.size, THUMBNAIL);
    let (pixels, from) = picture.read_reduced(device, size)?;
    // The capture has only a few buffers.
    drop(picture);
    jpeg::encode(&pixels, from, size, THUMBNAIL_QUALITY)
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
                    assert!(system::is_monitor(source.target) && display.width > 0);
                    assert_eq!(source.id, format!("screen:{}", display.id));
                    assert_eq!(target, Some(source.target));
                }
                // It may have been closed by now.
                CaptureTarget::Window(_) => assert!(target.is_none_or(|t| t == source.target)),
                #[cfg(target_os = "linux")]
                CaptureTarget::Portal(_) => {
                    let display = source.display.as_ref().unwrap();
                    assert_eq!(source.id, format!("screen:{}", display.id));
                    assert_eq!(target, Some(source.target));
                }
                #[cfg(target_os = "linux")]
                CaptureTarget::Shared(_) => panic!("only the capture knows it"),
            }
        }
        let primary = |s: &SourceInfo| s.display.as_ref().is_some_and(|d| d.primary);
        assert!(all.iter().skip(1).all(|source| !primary(source)));
        assert_eq!(resolve("window:1"), None);
        assert_eq!(resolve("screen:0"), None);
        assert_eq!(resolve("nonsense"), None);
    }
}
