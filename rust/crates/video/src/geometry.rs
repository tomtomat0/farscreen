//! Picture size arithmetic. Pure, so it can be tested without a GPU.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Encoders reject or mangle very small pictures; smaller sources are padded with black.
const MIN_EDGE: u32 = 128;
pub const MAX_UNDERSCAN_PERCENT: f64 = 10.0;

/// Encoders need even sizes (4:2:0 chroma).
pub fn even(value: f64) -> u32 {
    ((value / 2.0).floor() * 2.0).max(2.0) as u32
}

fn round_even(value: f64) -> u32 {
    ((value / 2.0).round() * 2.0).max(2.0) as u32
}

/// Factor (<= 1) that makes `source` fit into `max`. Nothing is ever enlarged.
pub fn fit_scale(source: Size, max: Size) -> f64 {
    if source.width == 0 || source.height == 0 {
        return 1.0;
    }
    let x = f64::from(max.width.max(2)) / f64::from(source.width);
    let y = f64::from(max.height.max(2)) / f64::from(source.height);
    x.min(y).min(1.0)
}

/// Output size for a source: same shape, within `max`, never larger than the source, even.
pub fn output_size(source: Size, max: Size) -> Size {
    let scale = fit_scale(source, max);
    // At scale 1 an odd edge loses one pixel instead of gaining a resampled one.
    let size = if scale == 1.0 { even } else { round_even };
    let edge = |source: u32, max: u32| {
        let limit = even(f64::from(max)).max(MIN_EDGE);
        size(f64::from(source) * scale).max(MIN_EDGE).min(limit)
    };
    Size::new(
        edge(source.width, max.width),
        edge(source.height, max.height),
    )
}

/// Where `source` goes inside `output`: centred, shrunk by `underscan_percent`, black around it.
pub fn layout_inside(source: Size, output: Size, underscan_percent: f64) -> Rect {
    let shrink = 1.0 - underscan_percent.clamp(0.0, MAX_UNDERSCAN_PERCENT) / 100.0;
    let scale = fit_scale(source, output);
    let edge = |source: u32, output: u32| {
        let full = f64::from(output);
        let scaled = f64::from(source) * scale;
        // Rounding to even sizes leaves slivers of less than two pixels; fill them.
        let filled = if full - scaled < 2.0 { full } else { scaled };
        // Never empty: the video processor rejects a rectangle without area.
        let length = (filled * shrink).round().max(1.0);
        (((full - length) / 2.0).round() as u32, length as u32)
    };
    let (x, width) = edge(source.width, output.width);
    let (y, height) = edge(source.height, output.height);
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// True when two output sizes differ so much that keeping the old one would look bad.
pub fn size_drifted(current: Size, ideal: Size) -> bool {
    let off = |a: u32, b: u32| f64::from(a.abs_diff(b)) / f64::from(a.max(b).max(1)) > 0.12;
    off(current.width, ideal.width) || off(current.height, ideal.height)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HD: Size = Size::new(1920, 1080);

    #[test]
    fn scales_down_but_never_up() {
        assert_eq!(
            output_size(Size::new(2400, 1600), HD),
            Size::new(1620, 1080)
        );
        assert_eq!(output_size(Size::new(800, 600), HD), Size::new(800, 600));
        assert_eq!(output_size(Size::new(3840, 2160), HD), HD);
    }

    #[test]
    fn sizes_are_even_and_not_tiny() {
        assert_eq!(output_size(Size::new(801, 601), HD), Size::new(800, 600));
        assert_eq!(output_size(Size::new(20, 10), HD), Size::new(128, 128));
        let odd = output_size(Size::new(2560, 1369), HD);
        assert_eq!((odd.width % 2, odd.height % 2), (0, 0));
    }

    #[test]
    fn centres_and_shrinks() {
        let full = layout_inside(Size::new(2400, 1600), Size::new(1620, 1080), 0.0);
        assert_eq!(
            full,
            Rect {
                x: 0,
                y: 0,
                width: 1620,
                height: 1080
            }
        );
        let border = layout_inside(Size::new(2400, 1600), Size::new(1620, 1080), 10.0);
        assert_eq!(
            border,
            Rect {
                x: 81,
                y: 54,
                width: 1458,
                height: 972
            }
        );
        // More than ten percent is treated as ten.
        assert_eq!(
            layout_inside(Size::new(2400, 1600), Size::new(1620, 1080), 50.0),
            border
        );
        let small = layout_inside(Size::new(40, 40), Size::new(128, 128), 0.0);
        assert_eq!(
            small,
            Rect {
                x: 44,
                y: 44,
                width: 40,
                height: 40
            }
        );
    }

    #[test]
    fn odd_sources_fill_the_output() {
        let rect = layout_inside(Size::new(801, 601), Size::new(800, 600), 0.0);
        assert_eq!(
            rect,
            Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            }
        );
    }

    #[test]
    fn extreme_shapes_keep_an_area() {
        let rect = layout_inside(Size::new(10_000, 1), Size::new(128, 128), 10.0);
        assert!(rect.width >= 1 && rect.height >= 1);
    }

    #[test]
    fn drift_needs_a_real_change() {
        assert!(!size_drifted(Size::new(1000, 1000), Size::new(900, 1000)));
        assert!(size_drifted(Size::new(1000, 1000), Size::new(1000, 800)));
    }
}
