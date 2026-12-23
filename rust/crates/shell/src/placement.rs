//! Where the panel goes: next to the tray icon, whichever screen edge the taskbar is on.
//! Every value is in physical pixels, so displays with different scale factors need no conversion.
//! On Linux they are the pixels of GTK, which are the same for all displays of an X server.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn right(&self) -> i32 {
        self.x + self.width
    }

    pub const fn bottom(&self) -> i32 {
        self.y + self.height
    }

    pub const fn center(&self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }

    pub const fn contains(&self, (x, y): (i32, i32)) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Display {
    pub bounds: Rect,
    pub work_area: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

/// Edge the taskbar occupies: the biggest strip missing from the work area, else the edge nearest to the tray icon.
pub fn taskbar_edge(display: &Display, tray: Option<&Rect>) -> Edge {
    let (b, w) = (&display.bounds, &display.work_area);
    let strips = [
        (Edge::Bottom, b.bottom() - w.bottom()),
        (Edge::Top, w.y - b.y),
        (Edge::Left, w.x - b.x),
        (Edge::Right, b.right() - w.right()),
    ];
    // An application bar may reserve space on another edge, so prefer the strip the icon is in.
    if let Some(center) = tray.map(Rect::center).filter(|c| b.contains(*c)) {
        let (cx, cy) = center;
        if !w.contains(center) {
            let inside = |edge: Edge| match edge {
                Edge::Bottom => cy >= w.bottom(),
                Edge::Top => cy < w.y,
                Edge::Left => cx < w.x,
                Edge::Right => cx >= w.right(),
            };
            if let Some(edge) = biggest(strips.into_iter().filter(|(e, _)| inside(*e))) {
                return edge;
            }
        }
        if strips.iter().all(|(_, size)| *size <= 0) {
            // Auto-hidden taskbar: nothing is reserved. Negated, so the nearest edge is the biggest.
            let distances = [
                (Edge::Bottom, cy - b.bottom()),
                (Edge::Top, b.y - cy),
                (Edge::Left, b.x - cx),
                (Edge::Right, cx - b.right()),
            ];
            return biggest(distances.into_iter()).unwrap_or(Edge::Bottom);
        }
    }
    biggest(strips.into_iter().filter(|(_, size)| *size > 0)).unwrap_or(Edge::Bottom)
}

/// The first one wins a tie, as a stable sort would give.
fn biggest(strips: impl Iterator<Item = (Edge, i32)>) -> Option<Edge> {
    strips
        .reduce(|best, next| if next.1 > best.1 { next } else { best })
        .map(|(edge, _)| edge)
}

/// Where a dragged panel stays, or `None` when it was dropped at its usual place: then it follows the
/// tray icon again.
pub(crate) fn dragged_to(at: Rect, home: Rect) -> Option<(i32, i32)> {
    const SNAP: i32 = 4;
    ((at.x - home.x).abs() > SNAP || (at.y - home.y).abs() > SNAP).then_some((at.x, at.y))
}

/// Panel bounds. `tray` may be missing or bogus (icon in the overflow flyout, not placed yet): then
/// the corner where the notification area normally sits is used.
pub fn panel_bounds(tray: Option<Rect>, display: &Display, size: (i32, i32), margin: i32) -> Rect {
    let w = &display.work_area;
    let width = size.0.min(w.width - 2 * margin);
    let height = size.1.min(w.height - 2 * margin);
    let tray = tray.filter(|t| t.width > 0 && t.height > 0 && display.bounds.contains(t.center()));
    let edge = taskbar_edge(display, tray.as_ref());
    let (left, top) = (w.x + margin, w.y + margin);
    // `max` keeps the range valid on a display smaller than the margins.
    let right = (w.right() - margin - width).max(left);
    let bottom = (w.bottom() - margin - height).max(top);
    let (center_x, center_y) = tray.map_or((right, bottom), |t| {
        (t.center().0 - width / 2, t.center().1 - height / 2)
    });
    let x = match edge {
        Edge::Left => left,
        Edge::Right => right,
        _ => center_x.clamp(left, right),
    };
    let y = match edge {
        Edge::Top => top,
        Edge::Bottom => bottom,
        _ => center_y.clamp(top, bottom),
    };
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (i32, i32) = (400, 640);

    #[test]
    fn a_drag_is_remembered_until_the_panel_is_back_home() {
        let home = Rect::new(1500, 400, 400, 640);
        let at = |x, y| dragged_to(Rect { x, y, ..home }, home);
        assert_eq!(at(1000, 400), Some((1000, 400)));
        assert_eq!(at(1500, 395), Some((1500, 395)));
        assert_eq!(at(1497, 404), None);
        assert_eq!(at(1500, 400), None);
    }

    fn inside(p: &Rect, area: &Rect) -> bool {
        p.x >= area.x && p.y >= area.y && p.right() <= area.right() && p.bottom() <= area.bottom()
    }

    #[test]
    fn next_to_the_tray_for_every_taskbar_edge() {
        let bounds = Rect::new(0, 0, 1600, 1067);
        let cases = [
            (
                Edge::Bottom,
                Rect::new(0, 0, 1600, 1019),
                Rect::new(1300, 1027, 24, 32),
                (1112, 367),
            ),
            (
                Edge::Top,
                Rect::new(0, 48, 1600, 1019),
                Rect::new(1300, 8, 24, 32),
                (1112, 60),
            ),
            (
                Edge::Left,
                Rect::new(60, 0, 1540, 1067),
                Rect::new(16, 900, 24, 24),
                (72, 415),
            ),
            (
                Edge::Right,
                Rect::new(0, 0, 1540, 1067),
                Rect::new(1550, 900, 24, 24),
                (1128, 415),
            ),
        ];
        for (edge, work_area, tray, at) in cases {
            let display = Display { bounds, work_area };
            assert_eq!(taskbar_edge(&display, Some(&tray)), edge);
            let p = panel_bounds(Some(tray), &display, SIZE, 12);
            assert_eq!((p.x, p.y), at, "{edge:?}");
            assert!(inside(&p, &work_area));
        }
    }

    #[test]
    fn copes_with_odd_input() {
        let left = Display {
            bounds: Rect::new(-2560, -300, 2560, 1440),
            work_area: Rect::new(-2560, -300, 2560, 1380),
        };
        assert!(inside(
            &panel_bounds(Some(Rect::new(-150, 1088, 32, 48)), &left, (600, 960), 18),
            &left.work_area
        ));

        // No tray bounds, or bounds on another display: bottom-right corner.
        let main = Display {
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1032),
        };
        let corner = Rect::new(1508, 380, 400, 640);
        for tray in [
            None,
            Some(Rect::default()),
            Some(Rect::new(-500, 10, 24, 24)),
        ] {
            assert_eq!(panel_bounds(tray, &main, SIZE, 12), corner);
        }

        // Auto-hidden taskbar at the top, and displays smaller than the panel.
        let auto = Display {
            bounds: main.bounds,
            work_area: main.bounds,
        };
        assert_eq!(
            taskbar_edge(&auto, Some(&Rect::new(1700, 4, 24, 24))),
            Edge::Top
        );
        let tiny = Display {
            bounds: Rect::new(0, 0, 380, 500),
            work_area: Rect::new(0, 0, 380, 460),
        };
        assert!(inside(
            &panel_bounds(None, &tiny, SIZE, 12),
            &tiny.work_area
        ));
        let absurd = Display {
            bounds: Rect::new(0, 0, 10, 10),
            work_area: Rect::new(0, 0, 10, 10),
        };
        panel_bounds(None, &absurd, SIZE, 12);
    }
}
