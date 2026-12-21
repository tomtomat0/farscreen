//! `test/engine/capture-logic.test.ts`: the sizes that video uses for the engine's pipelines.

use farscreen_video::geometry::{Rect, Size, layout_inside, output_size, size_drifted};

const HD: Size = Size {
    width: 1920,
    height: 1080,
};

#[test]
fn output_size_keeps_the_shape_stays_even_never_enlarges() {
    assert_eq!(
        output_size(Size::new(2400, 1600), HD),
        Size::new(1620, 1080)
    );
    assert_eq!(output_size(Size::new(1001, 701), HD), Size::new(1000, 700));
    assert_eq!(output_size(HD, Size::new(3840, 2160)), HD);
    assert_eq!(output_size(Size::new(60, 30), HD), Size::new(128, 128));
    for w in (130..4000).step_by(137) {
        for h in (130..3000).step_by(211) {
            let out = output_size(Size::new(w, h), HD);
            assert!(
                out.width.is_multiple_of(2) && out.height.is_multiple_of(2),
                "{w}x{h}"
            );
            assert!(out.width <= 1920 && out.height <= 1080, "{w}x{h}");
            assert!(out.width <= w && out.height <= h, "{w}x{h}");
            if out.width.min(out.height) > 128 {
                let shape = f64::from(out.width) / f64::from(out.height);
                let wanted = f64::from(w) / f64::from(h);
                assert!((shape / wanted - 1.0).abs() < 0.02, "{w}x{h}");
            }
        }
    }
}

#[test]
fn layout_centres_and_pads() {
    let full = Size::new(1280, 720);
    let rect = |x, y, width, height| Rect {
        x,
        y,
        width,
        height,
    };
    assert_eq!(layout_inside(full, full, 0.0), rect(0, 0, 1280, 720));
    assert_eq!(layout_inside(full, full, 5.0), rect(32, 18, 1216, 684));
    // A window that became narrower sits between black bars instead of being stretched.
    assert_eq!(
        layout_inside(Size::new(600, 720), full, 0.0),
        rect(340, 0, 600, 720)
    );
    let odd = layout_inside(Size::new(1001, 701), Size::new(1000, 700), 0.0);
    assert_eq!(odd, rect(0, 0, 1000, 700));
    assert!(!size_drifted(Size::new(1000, 700), Size::new(1040, 700)));
    assert!(size_drifted(Size::new(1000, 700), Size::new(1600, 900)));
}
