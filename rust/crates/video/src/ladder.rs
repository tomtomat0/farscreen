//! Chooses a smaller picture when the bitrate does not suffice for the full one. Below some rate
//! an encoder cannot make a picture any worse: it sends more than it should, and the network
//! falls behind. Pure, so it can be tested without an encoder.

use std::time::Duration;

use crate::clock::Timestamp;
use crate::geometry::{Size, output_size};

/// Share of the full edge length, largest first.
const STEPS: [f64; 4] = [1.0, 2.0 / 3.0, 0.5, 1.0 / 3.0];
/// What a moving picture needs at least: 3 Mbit/s at 1080p30, seen with Intel's encoder.
const BITS_PER_PIXEL: f64 = 0.048;
/// How long and how far the encoder has to send too much before the picture shrinks. The bitrate
/// alone does not tell: a still desktop needs almost nothing and should stay sharp.
const TOO_LONG: Duration = Duration::from_millis(1500);
const TOO_MUCH: f64 = 1.2;
/// The same where the bitrate looks sufficient. Short peaks are normal there.
const FAR_TOO_MUCH: f64 = 1.6;
/// Growing needs this much more than the minimum, for this long.
const MARGIN: f64 = 1.4;
const GROW_AFTER: Duration = Duration::from_secs(3);
/// Also for a low bitrate, when the picture has calmed down enough to fit the larger size.
const CALM_AFTER: Duration = Duration::from_secs(8);
const CALM: f64 = 0.5;
/// Growing back too soon costs two key frames. Each time the calm must last twice as long.
const CALM_MAX: Duration = Duration::from_secs(120);
/// Window for measuring what the encoder sends.
const WINDOW: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy)]
pub(crate) struct Load {
    /// The size without any reduction.
    pub full: Size,
    pub fps: u32,
    pub kbps: u32,
    /// Total output of the encoder so far.
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct Ladder {
    step: usize,
    /// Start of the measuring window and the bytes counted by then.
    window: Option<(Timestamp, u64)>,
    over_since: Option<Timestamp>,
    /// What the encoder sent when it could not follow, for every step.
    needed: [f64; STEPS.len()],
    rich_since: Option<Timestamp>,
    calm_since: Option<Timestamp>,
    calm_after: Duration,
    grown_calm: bool,
    /// Content alone never makes the picture grow, for receivers that restart for every size.
    steady: bool,
}

impl Ladder {
    pub fn new(steady: bool) -> Self {
        Self {
            step: 0,
            window: None,
            over_since: None,
            needed: [0.0; STEPS.len()],
            rich_since: None,
            calm_since: None,
            calm_after: CALM_AFTER,
            grown_calm: false,
            steady,
        }
    }

    /// The size to encode.
    pub fn size(&self, full: Size) -> Size {
        size_at(self.step, full)
    }

    /// After a gap in the stream the measurement begins again.
    pub fn restart(&mut self) {
        self.window = None;
        self.over_since = None;
        self.rich_since = None;
        self.calm_since = None;
    }

    /// Call often. True when [`Ladder::size`] has changed.
    pub fn update(&mut self, now: Timestamp, load: Load) -> bool {
        let Some((start, bytes)) = self.window else {
            self.window = Some((now, load.bytes));
            return false;
        };
        let elapsed = now.since(start);
        if elapsed < WINDOW {
            return false;
        }
        self.window = Some((now, load.bytes));
        let sent = load.bytes.saturating_sub(bytes) as f64 * 8.0 / 1000.0 / elapsed.as_secs_f64();
        let target = f64::from(load.kbps);

        let short = target < floor_kbps(self.size(load.full), load.fps);
        let over = sent > target * if short { TOO_MUCH } else { FAR_TOO_MUCH };
        // A sustained state counts from the start of its first window.
        let lasts = |since: &mut Option<Timestamp>, is: bool, wanted: Duration| {
            if !is {
                *since = None;
                return false;
            }
            now.since(*since.get_or_insert(start)) >= wanted
        };
        if lasts(&mut self.over_since, over, TOO_LONG) {
            let next = self.step + 1;
            if next < STEPS.len() && size_at(next, load.full) != self.size(load.full) {
                if self.grown_calm {
                    self.calm_after = (self.calm_after * 2).min(CALM_MAX);
                }
                self.needed[self.step] = sent;
                return self.change(next, false);
            }
        }
        if self.step == 0 {
            return false;
        }
        let larger = size_at(self.step - 1, load.full);
        let needs = floor_kbps(larger, load.fps).max(self.needed[self.step - 1]);
        let rich = target >= needs * MARGIN;
        if lasts(&mut self.rich_since, rich, GROW_AFTER) {
            return self.change(self.step - 1, false);
        }
        let growth = pixels(larger) / pixels(self.size(load.full));
        let calm = !self.steady && sent * growth < target * CALM;
        if lasts(&mut self.calm_since, calm, self.calm_after) {
            return self.change(self.step - 1, true);
        }
        false
    }

    fn change(&mut self, step: usize, calm: bool) -> bool {
        self.step = step;
        self.grown_calm = calm;
        self.restart();
        true
    }
}

fn size_at(step: usize, full: Size) -> Size {
    let share = STEPS[step];
    let edge = |edge: u32| (f64::from(edge) * share).round() as u32;
    // Same shape and even edges, as for any other limit.
    output_size(full, Size::new(edge(full.width), edge(full.height)))
}

fn pixels(size: Size) -> f64 {
    f64::from(size.width) * f64::from(size.height)
}

fn floor_kbps(size: Size, fps: u32) -> f64 {
    pixels(size) * f64::from(fps) * BITS_PER_PIXEL / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: Size = Size::new(1920, 1080);

    struct Test {
        ladder: Ladder,
        now: Timestamp,
        bytes: u64,
        changes: Vec<(f64, u32)>,
    }

    impl Test {
        fn new(steady: bool) -> Self {
            Self {
                ladder: Ladder::new(steady),
                now: Timestamp(0),
                bytes: 0,
                changes: Vec::new(),
            }
        }

        /// An encoder at 30 fps that needs `needs` kbit/s for the full size at its worst quality.
        fn run(&mut self, seconds: u32, kbps: u32, needs: f64) {
            for _ in 0..seconds * 10 {
                let share = pixels(self.ladder.size(FULL)) / pixels(FULL);
                let sent = f64::from(kbps).max(needs * share).min(needs * share * 4.0);
                self.bytes += (sent * 1000.0 / 8.0 / 10.0) as u64;
                self.now = self.now + Duration::from_millis(100);
                let load = Load {
                    full: FULL,
                    fps: 30,
                    kbps,
                    bytes: self.bytes,
                };
                if self.ladder.update(self.now, load) {
                    let at = self.now.since(Timestamp(0)).as_secs_f64();
                    self.changes.push((at, self.ladder.size(FULL).height));
                }
            }
        }

        fn heights(&self) -> Vec<u32> {
            self.changes.iter().map(|change| change.1).collect()
        }
    }

    #[test]
    fn enough_bitrate_changes_nothing() {
        let mut test = Test::new(false);
        test.run(60, 4000, 3000.0);
        test.run(60, 3000, 3000.0);
        assert_eq!(test.heights(), [0u32; 0]);
    }

    #[test]
    fn shrinks_until_the_encoder_can_follow() {
        let mut test = Test::new(false);
        test.run(20, 1000, 3000.0);
        assert_eq!(test.heights(), [720, 540]);
        assert!(test.changes[1].0 < 5.0, "{:?}", test.changes);
        test.run(20, 100, 3000.0);
        assert_eq!(test.heights(), [720, 540, 360]);
    }

    #[test]
    fn a_still_desktop_stays_sharp() {
        let mut test = Test::new(false);
        test.run(60, 1000, 100.0);
        assert_eq!(test.heights(), [0u32; 0]);
    }

    #[test]
    fn grows_back_with_the_bitrate_but_not_at_its_edge() {
        let mut test = Test::new(false);
        test.run(10, 2000, 3000.0);
        assert_eq!(test.heights(), [720]);
        // Enough for the full size, but only just.
        test.run(30, 3300, 3000.0);
        assert_eq!(test.heights(), [720]);
        test.run(5, 4500, 3000.0);
        assert_eq!(test.heights(), [720, 1080]);
    }

    #[test]
    fn grows_back_when_the_picture_calms_down() {
        let mut test = Test::new(false);
        test.run(10, 2000, 3000.0);
        test.run(15, 2000, 50.0);
        assert_eq!(test.heights(), [720, 1080]);
        // The second time it takes longer to believe it.
        test.run(10, 2000, 3000.0);
        test.run(15, 2000, 50.0);
        assert_eq!(test.heights(), [720, 1080, 720]);
        test.run(5, 2000, 50.0);
        assert_eq!(test.heights(), [720, 1080, 720, 1080]);

        let mut steady = Test::new(true);
        steady.run(10, 2000, 3000.0);
        steady.run(60, 2000, 50.0);
        assert_eq!(steady.heights(), [720]);
    }

    #[test]
    fn very_hard_pictures_do_not_make_it_flap() {
        let mut test = Test::new(false);
        test.run(60, 6000, 12_000.0);
        assert_eq!(test.heights(), [720]);
        test.run(10, 17_000, 12_000.0);
        assert_eq!(test.heights(), [720, 1080]);
    }

    #[test]
    fn small_sources_are_left_alone() {
        let mut ladder = Ladder::new(false);
        let tiny = Size::new(128, 128);
        for second in 0..30 {
            let load = Load {
                full: tiny,
                fps: 30,
                kbps: 10,
                bytes: second * 100_000,
            };
            assert!(!ladder.update(Timestamp(second as i64 * 10_000_000), load));
        }
    }
}
