//! What capture and the list of sources ask an X server.

use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, ImageOrder, MapState, Screen, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::error::{Context, Result, VideoError};
use crate::geometry::Size;

x11rb::atom_manager! {
    /// Names that the X server knows by number.
    pub(crate) Atoms: AtomsCookie {
        EDID,
        UTF8_STRING,
        WM_STATE,
        _GTK_FRAME_EXTENTS,
        _NET_CLIENT_LIST,
        _NET_CLIENT_LIST_STACKING,
        _NET_CURRENT_DESKTOP,
        _NET_WM_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
    }
}

/// A connection of its own, closed when dropped.
pub(crate) struct Server {
    pub conn: RustConnection,
    pub atoms: Atoms,
    screen: usize,
}

/// A place on the screen, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Area {
    pub x: i32,
    pub y: i32,
    pub size: Size,
}

impl Area {
    /// The part of it that lies in `other`; without a size when there is none.
    fn within(self, other: Self) -> Self {
        let cut = |from: i32, size: u32, start: i32, length: u32| {
            let end = (from + size as i32).min(start + length as i32);
            let from = from.max(start);
            (from, (end - from).max(0) as u32)
        };
        let (x, width) = cut(self.x, self.size.width, other.x, other.size.width);
        let (y, height) = cut(self.y, self.size.height, other.y, other.size.height);
        Self {
            x,
            y,
            size: Size::new(width, height),
        }
    }
}

pub(crate) struct Monitor {
    /// The atom of its name; None for a server that does not know monitors.
    pub name: Atom,
    pub area: Area,
    pub primary: bool,
    pub outputs: Vec<u32>,
}

impl Server {
    pub fn connect() -> Result<Self> {
        let (conn, screen) = RustConnection::connect(None).context("connect to the X server")?;
        let atoms = Atoms::new(&conn)
            .context("ask the X server")?
            .reply()
            .context("ask the X server")?;
        Ok(Self {
            conn,
            atoms,
            screen,
        })
    }

    pub fn screen(&self) -> &Screen {
        &self.conn.setup().roots[self.screen]
    }

    pub fn root(&self) -> Window {
        self.screen().root
    }

    /// Whether pictures with this depth and visual are four bytes per pixel in the order blue,
    /// green, red. All servers of the last decades on ordinary computers have that.
    pub fn is_plain(&self, depth: u8, visual: u32) -> bool {
        let setup = self.conn.setup();
        let four_bytes = setup.pixmap_formats.iter().any(|format| {
            format.depth == depth && format.bits_per_pixel == 32 && format.scanline_pad == 32
        });
        let screen = self.screen();
        let mut visuals = screen.allowed_depths.iter().flat_map(|d| &d.visuals);
        let masks = visuals.find(|known| known.visual_id == visual);
        matches!(depth, 24 | 32)
            && four_bytes
            && setup.image_byte_order == ImageOrder::LSB_FIRST
            && masks.is_some_and(|known| {
                (known.red_mask, known.green_mask, known.blue_mask) == (0xff_0000, 0xff00, 0xff)
            })
    }

    /// The monitors, or the whole screen where the server knows none.
    pub fn monitors(&self) -> Result<Vec<Monitor>> {
        const WHAT: &str = "list the monitors";
        let root = self.conn.get_geometry(self.root()).context(WHAT)?;
        let root = root.reply().context(WHAT)?;
        let whole = Area {
            x: 0,
            y: 0,
            size: Size::new(root.width.into(), root.height.into()),
        };
        let version = self.conn.randr_query_version(1, 5);
        let version = version.ok().and_then(|cookie| cookie.reply().ok());
        let mut found = Vec::new();
        if version.is_some_and(|v| (v.major_version, v.minor_version) >= (1, 5)) {
            let reply = self.conn.randr_get_monitors(self.root(), true);
            for monitor in reply.context(WHAT)?.reply().context(WHAT)?.monitors {
                found.push(Monitor {
                    name: monitor.name,
                    // Xvfb and `xrandr --setmonitor` have monitors that are larger than the
                    // screen, and the server gives no picture of what is beyond its edge.
                    area: Area {
                        x: monitor.x.into(),
                        y: monitor.y.into(),
                        size: Size::new(monitor.width.into(), monitor.height.into()),
                    }
                    .within(whole),
                    primary: monitor.primary,
                    outputs: monitor.outputs,
                });
            }
        }
        found.retain(|monitor| monitor.area.size.width > 0 && monitor.area.size.height > 0);
        if found.is_empty() {
            found.push(Monitor {
                name: 0,
                area: whole,
                primary: true,
                outputs: Vec::new(),
            });
        }
        Ok(found)
    }

    /// Numbers in a property of 32-bit values; empty when there is no such property.
    pub fn numbers(&self, window: Window, property: Atom) -> Vec<u32> {
        let cookie = self
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, 0x1_0000);
        let reply = cookie.ok().and_then(|cookie| cookie.reply().ok());
        let values = reply.and_then(|reply| Some(reply.value32()?.collect()));
        values.unwrap_or_default()
    }

    /// Text in a property; empty when there is no such property.
    pub fn text(&self, window: Window, property: Atom) -> String {
        let cookie = self
            .conn
            .get_property(false, window, property, AtomEnum::ANY, 0, 1024);
        let reply = cookie.ok().and_then(|cookie| cookie.reply().ok());
        let Some(reply) = reply.filter(|reply| reply.format == 8) else {
            return String::new();
        };
        if reply.type_ == u32::from(AtomEnum::STRING) {
            // Latin-1
            return reply.value.iter().map(|byte| char::from(*byte)).collect();
        }
        String::from_utf8_lossy(&reply.value).into_owned()
    }

    /// The window directly below the root that contains `window`: the frame that the window
    /// manager puts around it, or the window itself.
    pub fn frame_of(&self, window: Window) -> Result<Window> {
        let mut current = window;
        // Frames are two or three deep.
        for _ in 0..64 {
            let tree = self.conn.query_tree(current).map_err(gone)?;
            let tree = tree.reply().map_err(gone)?;
            if tree.parent == tree.root || tree.parent == 0 {
                return Ok(current);
            }
            current = tree.parent;
        }
        Err(VideoError::CaptureUnsupported)
    }

    /// Has to come before all other requests of that extension. Its absence shows later.
    pub fn use_composite(&self) {
        let version = self.conn.composite_query_version(0, 4);
        let _ = version.is_ok_and(|cookie| cookie.reply().is_ok());
    }

    /// Asks the server to keep the whole picture of `window`, also of its covered parts.
    pub fn redirect(&self, window: Window) -> Result<()> {
        const WHAT: &str = "keep the picture of a covered window";
        self.conn
            .composite_redirect_window(window, Redirect::AUTOMATIC)
            .context(WHAT)?
            .check()
            .context(WHAT)
    }

    /// Whether another window hides a part of `frame`, or it reaches beyond the screen.
    pub fn is_covered(&self, frame: Window) -> Result<bool> {
        const WHAT: &str = "look at the windows";
        let root = self.root();
        let area = |window| -> Option<Area> {
            let place = self.conn.get_geometry(window).ok()?.reply().ok()?;
            let border = 2 * u32::from(place.border_width);
            Some(Area {
                x: place.x.into(),
                y: place.y.into(),
                size: Size::new(
                    u32::from(place.width) + border,
                    u32::from(place.height) + border,
                ),
            })
        };
        let (Some(own), Some(screen)) = (area(frame), area(root)) else {
            return Err(VideoError::SourceGone);
        };
        if !screen.contains(own) {
            return Ok(true);
        }
        let tree = self.conn.query_tree(root).context(WHAT)?;
        let above = tree.reply().context(WHAT)?.children;
        let above = above.into_iter().rev().take_while(|other| *other != frame);
        let covers = |window| {
            let shown = self.conn.get_window_attributes(window).ok()?.reply().ok()?;
            let visible =
                shown.map_state == MapState::VIEWABLE && shown.class == WindowClass::INPUT_OUTPUT;
            (visible && area(window)?.overlaps(own)).then_some(())
        };
        Ok(above.into_iter().any(|window| covers(window).is_some()))
    }
}

/// Of a request about a window, which can have been closed at any time.
pub(crate) fn gone(error: impl std::fmt::Display) -> VideoError {
    tracing::debug!(%error, "the window does not answer");
    VideoError::SourceGone
}

impl Area {
    fn right(self) -> i32 {
        self.x + self.size.width as i32
    }

    fn bottom(self) -> i32 {
        self.y + self.size.height as i32
    }

    fn contains(self, other: Self) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    /// Without so much at the left, right, top and bottom. At least one pixel is left.
    pub fn cut(self, [left, right, top, bottom]: [u32; 4]) -> Self {
        let width = self.size.width.saturating_sub(left.saturating_add(right));
        let height = self.size.height.saturating_sub(top.saturating_add(bottom));
        if width == 0 || height == 0 {
            return self;
        }
        Self {
            x: self.x + left as i32,
            y: self.y + top as i32,
            size: Size::new(width, height),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, y: i32, width: u32, height: u32) -> Area {
        Area {
            x,
            y,
            size: Size::new(width, height),
        }
    }

    #[test]
    fn areas_overlap_only_with_a_common_pixel() {
        let one = area(0, 0, 10, 10);
        assert!(one.overlaps(area(9, 9, 5, 5)));
        assert!(!one.overlaps(area(10, 0, 5, 5)));
        assert!(!one.overlaps(area(-5, 0, 5, 5)));
        assert!(one.contains(area(0, 0, 10, 10)));
        assert!(!one.contains(area(0, 1, 10, 10)));
    }

    #[test]
    fn shadows_are_cut_off() {
        assert_eq!(area(0, 0, 100, 80).cut([5, 6, 7, 8]), area(5, 7, 89, 65));
        // Nonsense is ignored.
        assert_eq!(area(0, 0, 10, 10).cut([5, 5, 0, 0]), area(0, 0, 10, 10));
        assert_eq!(
            area(0, 0, 10, 10).cut([u32::MAX, 9, 0, 0]),
            area(0, 0, 10, 10)
        );
    }
}
