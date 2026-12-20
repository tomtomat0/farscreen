//! Decides when the next picture leaves. Screen capture only delivers pictures when something
//! changes; encoders and receivers need them flowing all the time.

use std::time::Duration;

use crate::clock::{Timestamp, ticks};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// A picture every 1/fps, also when nothing changes. For recordings and AirPlay.
    Constant,
    /// New pictures leave at once, unchanged ones are repeated slowly. For WebRTC.
    Live,
}

const LIVE_REPEAT: Duration = Duration::from_millis(125);
/// The first repeat comes sooner: encoders use it to sharpen the picture right after a change.
const LIVE_FIRST_REPEAT: Duration = Duration::from_millis(50);
/// A producer that is silent this long has stopped for a while. Films at 8 fps and more never
/// are, so no repeat comes between two of their pictures.
const PRODUCER_SILENT: Duration = Duration::from_millis(125);

/// Where a picture from the capture comes from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Moment {
    /// On the clock of the screen, exact.
    pub drawn: Timestamp,
    /// When it became available, which varies by some milliseconds.
    pub arrived: Timestamp,
}

/// Screens change in steps of their refresh, and so does what capture delivers. Sending at our own
/// pace would look at those steps at a moment that wanders: whenever it passes the edge between
/// two pictures, one is shown twice and the next one never. So both kinds of pacing follow the
/// pictures. All times are on the performance counter, also those that Windows gives to pictures.
#[derive(Debug)]
pub(crate) struct Pacer {
    pacing: Pacing,
    interval: Duration,
    /// Constant: when the next picture leaves.
    due: Timestamp,
    /// Live: when the next picture should have been drawn.
    goal: Timestamp,
    sent_at: Option<Timestamp>,
    /// The picture that left last was a repeat.
    repeating: bool,
    /// Pictures come from a producer that sets the pace, so both kinds of pacing send new ones
    /// at once, and repeat only when the producer is silent.
    producer: bool,
}

impl Pacer {
    pub fn new(pacing: Pacing, fps: u32, now: Timestamp) -> Self {
        Self {
            pacing,
            interval: interval(fps),
            due: now,
            goal: now,
            sent_at: None,
            repeating: false,
            producer: false,
        }
    }

    /// For a producer instead of a capture, or back.
    pub fn follow_producer(&mut self, producer: bool, now: Timestamp) {
        if self.producer != producer {
            self.producer = producer;
            self.restart(now);
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.interval = interval(fps);
    }

    /// Begins anew after a gap in the stream.
    pub fn restart(&mut self, now: Timestamp) {
        *self = Self {
            interval: self.interval,
            producer: self.producer,
            ..Self::new(self.pacing, 1, now)
        };
    }

    /// How far a picture may be ahead of its time. The source often runs at exactly our rate;
    /// its jitter must not cost a picture.
    fn tolerance(&self) -> Duration {
        self.interval / 4
    }

    /// When to send next. `fresh` is the drawing time of a picture that has not been sent yet;
    /// `urgent` asks for a picture as soon as the frame rate allows.
    pub fn next(&self, fresh: Option<Timestamp>, urgent: bool) -> Timestamp {
        if self.producer {
            return self.next_for_producer(fresh, urgent);
        }
        let (Pacing::Live, Some(sent_at)) = (self.pacing, self.sent_at) else {
            return self.due;
        };
        // After a late picture the next one may follow sooner, but never right behind it.
        let earliest = sent_at + self.interval / 2;
        match fresh {
            Some(drawn) if drawn >= self.goal - self.tolerance() => earliest,
            // Too early for our rate. Usually a later one takes its place in time; if none
            // comes, this one is the last and must not be lost.
            Some(_) => earliest.max(self.goal + self.tolerance()),
            None if urgent => sent_at + self.interval * 3 / 4,
            None if self.repeating => sent_at + LIVE_REPEAT.max(self.interval),
            None => sent_at + LIVE_FIRST_REPEAT.max(self.interval),
        }
    }

    fn next_for_producer(&self, fresh: Option<Timestamp>, urgent: bool) -> Timestamp {
        let Some(sent_at) = self.sent_at else {
            return self.due;
        };
        let earliest = sent_at + self.interval / 2;
        match fresh {
            // A time before the last picture's is a new clock, after a seek for example.
            Some(drawn) if drawn >= self.goal - self.tolerance() || self.restarted(drawn) => {
                earliest
            }
            // Too early for our rate, see `next`. Producer and clock differ, so the wait is
            // counted from the last picture.
            Some(_) => earliest.max(sent_at + self.interval + self.tolerance()),
            None if urgent => sent_at + self.interval * 3 / 4,
            None if self.repeating && self.pacing == Pacing::Constant => sent_at + self.interval,
            None if self.repeating => sent_at + LIVE_REPEAT.max(self.interval),
            None => sent_at + PRODUCER_SILENT.max(self.interval * 2),
        }
    }

    /// The goal is never further than this from the last picture, see `sent`.
    fn restarted(&self, drawn: Timestamp) -> bool {
        drawn + self.interval * 5 / 4 < self.goal
    }

    /// Notes that a picture has left. `fresh` tells where a new one comes from, and `step` the
    /// usual time between two pictures from the capture.
    pub fn sent(&mut self, now: Timestamp, fresh: Option<Moment>, step: Duration) {
        self.repeating = fresh.is_none();
        self.sent_at = Some(now);
        let pacing = match self.producer {
            true => Pacing::Live,
            false => self.pacing,
        };
        match pacing {
            Pacing::Constant => {
                let nudge = fresh.map_or(0, |fresh| self.nudge(fresh.arrived, step));
                // On from the planned time, so lateness does not add up to a lower rate. After a
                // longer delay some turns are left out: catching up would mean a series of
                // pictures at odd moments.
                let (interval, late) = (ticks(self.interval), now.0 - self.due.0);
                let turns = 1 + (late + interval / 2).max(0) / interval;
                self.due = Timestamp(self.due.0 + turns * interval + nudge);
            }
            Pacing::Live => {
                let Some(Moment { drawn, .. }) = fresh else {
                    return;
                };
                let off = drawn.0 - self.goal.0;
                let tolerance = ticks(self.tolerance());
                self.goal = if off > tolerance || self.producer && self.restarted(drawn) {
                    drawn + self.interval
                } else {
                    // Follow the screen's clock, which is never exactly ours.
                    let follow = off.max(-tolerance) / 8;
                    Timestamp((self.goal + self.interval).0 + follow)
                };
            }
        }
    }

    /// Moves the rhythm towards the middle between the arrival of two pictures, where neither a
    /// late picture nor a late wake-up matters.
    fn nudge(&self, arrived: Timestamp, step: Duration) -> i64 {
        let (step, interval) = (ticks(step).max(1), ticks(self.interval));
        // A rate that does not fit the screen's has no such middle.
        let rest = interval % step;
        if rest.min(step - rest) > step / 20 {
            return 0;
        }
        let off = step / 2 - (self.due.0 - arrived.0).rem_euclid(step);
        if off.abs() > step / 4 {
            // Too close to the edge. Happens at the start and when the capture misses a refresh.
            off / 4
        } else {
            (off / 8).clamp(-interval / 50, interval / 50)
        }
    }
}

fn interval(fps: u32) -> Duration {
    Duration::from_secs(1) / fps.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: f64 = 10_000.0;
    const REFRESH: f64 = 1000.0 / 120.0;

    fn ms(value: f64) -> Timestamp {
        Timestamp((value * MS) as i64)
    }

    /// Runs the pacer against a source that draws at the given times, where every picture arrives
    /// `lag(n)` ms later. Returns when something left and which picture it was.
    fn run(
        (pacing, fps): (Pacing, u32),
        step: f64,
        drawn: &[f64],
        lag: impl Fn(usize) -> f64,
        until: f64,
    ) -> Vec<(f64, usize)> {
        let mut pacer = Pacer::new(pacing, fps, Timestamp(0));
        let mut sent: Vec<(f64, usize)> = Vec::new();
        let mut now = 0.0;
        while now < until {
            let newest = drawn
                .iter()
                .enumerate()
                .rfind(|(n, at)| *at + lag(*n) <= now);
            if let Some((index, at)) = newest {
                let new = sent.last().is_none_or(|last| last.1 != index);
                let fresh = new.then(|| ms(*at));
                if ms(now) >= pacer.next(fresh, false) {
                    let moment = fresh.map(|drawn| Moment {
                        drawn,
                        arrived: ms(*at + lag(index)),
                    });
                    pacer.sent(ms(now), moment, Duration::from_secs_f64(step / 1000.0));
                    sent.push((now, index));
                }
            }
            now += 0.1;
        }
        sent
    }

    fn no_lag(_: usize) -> f64 {
        0.0
    }

    /// Up to 5 ms, different every time.
    fn jitter(n: usize) -> f64 {
        (n * 7919 % 50) as f64 / 10.0
    }

    fn every(step: f64, until: f64) -> Vec<f64> {
        (0..)
            .map(|n| n as f64 * step)
            .take_while(|at| *at < until)
            .collect()
    }

    #[test]
    fn constant_holds_the_rate_of_a_still_picture() {
        for (fps, expected) in [(30, 300), (60, 600)] {
            let sent = run((Pacing::Constant, fps), 16.7, &[0.0], no_lag, 10_000.0).len();
            assert!((expected - 1..=expected + 1).contains(&sent), "{sent}");
        }
    }

    #[test]
    fn constant_limits_a_fast_source() {
        let drawn = every(REFRESH, 10_000.0);
        let sent = run((Pacing::Constant, 30), REFRESH, &drawn, no_lag, 10_000.0).len();
        assert!((299..=302).contains(&sent), "{sent}");
    }

    /// Pictures that the capture thins out come every 16 ms instead of every 16.7.
    #[test]
    fn constant_does_not_follow_a_wrong_rhythm() {
        let drawn = every(16.0, 20_000.0);
        let sent = run((Pacing::Constant, 30), 16.0, &drawn, jitter, 20_000.0).len();
        assert!((599..=602).contains(&sent), "{sent}");
    }

    #[test]
    fn constant_does_not_catch_up_after_a_long_stall() {
        let mut pacer = Pacer::new(Pacing::Constant, 50, Timestamp(0));
        let mut send = |at| {
            pacer.sent(ms(at), None, REFRESH_STEP);
            pacer.next(None, false)
        };
        assert_eq!(send(0.0), ms(20.0));
        assert_eq!(send(29.0), ms(40.0));
        assert_eq!(send(5011.0), ms(5040.0));
        assert_eq!(send(5040.0), ms(5060.0));
    }
    const REFRESH_STEP: Duration = Duration::from_micros(8333);

    /// A source at our own rate, whatever the moment it starts at: every picture once. Its clock
    /// differs from ours by a little, as a screen's does.
    #[test]
    fn no_picture_of_an_equally_fast_source_is_lost() {
        for pacing in [Pacing::Constant, Pacing::Live] {
            for phase in 0..8 {
                let step = 16.67;
                let mut drawn = every(step, 20_000.0);
                for at in &mut drawn {
                    *at += f64::from(phase) * 2.1;
                }
                let sent = run((pacing, 60), step, &drawn, jitter, 20_000.0);
                // Finding the right moment may take a second.
                let settled: Vec<usize> = sent.iter().skip(90).map(|sent| sent.1).collect();
                let wrong = settled.windows(2).filter(|pair| pair[1] != pair[0] + 1);
                assert_eq!(wrong.count(), 0, "{pacing:?}, phase {phase}");
            }
        }
    }

    /// Windows now and then hands out a picture one refresh later than usual, and from then on
    /// always. That may cost one picture, not a whole series.
    #[test]
    fn a_shifted_source_is_followed() {
        for pacing in [Pacing::Constant, Pacing::Live] {
            let mut drawn = every(2.0 * REFRESH, 10_000.0);
            for (n, at) in drawn.iter_mut().enumerate() {
                *at += (n / 150) as f64 * REFRESH;
            }
            let step = 2.0 * REFRESH;
            let sent = run((pacing, 60), step, &drawn, jitter, 10_000.0);
            let shown: Vec<usize> = sent.iter().skip(90).map(|sent| sent.1).collect();
            let lost: usize = shown
                .windows(2)
                .map(|pair| (pair[1] - pair[0]).max(1) - 1)
                .sum();
            let repeats = shown.windows(2).filter(|pair| pair[1] == pair[0]).count();
            assert!(
                lost <= 1 && repeats <= 4,
                "{pacing:?}: {lost} lost, {repeats} repeats"
            );
        }
    }

    /// Without a limited capture, when something else moves at the full rate of the screen.
    #[test]
    fn every_second_picture_of_a_twice_as_fast_source() {
        for pacing in [Pacing::Constant, Pacing::Live] {
            let drawn = every(REFRESH, 20_000.0);
            let sent = run((pacing, 60), REFRESH, &drawn, |n| jitter(n) / 2.0, 20_000.0);
            let settled: Vec<usize> = sent.iter().skip(90).map(|sent| sent.1).collect();
            let wrong = settled.windows(2).filter(|pair| pair[1] != pair[0] + 2);
            assert_eq!(wrong.count(), 0, "{pacing:?}");
        }
    }

    #[test]
    fn live_repeats_slowly() {
        let sent = run((Pacing::Live, 50), REFRESH, &[0.0], no_lag, 400.0);
        let times: Vec<f64> = sent.iter().map(|sent| sent.0).collect();
        let gaps: Vec<i64> = times
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).round() as i64)
            .collect();
        assert_eq!(gaps, [50, 125, 125]);
    }

    #[test]
    fn live_sends_changes_at_once_and_loses_none() {
        // The last two follow so closely that the second has to wait.
        let drawn = [0.0, 200.0, 333.0, 341.0];
        let sent = run((Pacing::Live, 60), REFRESH, &drawn, no_lag, 400.0);
        let first = |index| sent.iter().find(|sent| sent.1 == index).unwrap().0;
        assert!((first(1) - 200.0).abs() < 0.2);
        assert!((first(2) - 333.0).abs() < 0.2);
        assert!((350.0..355.0).contains(&first(3)), "{}", first(3));
    }

    /// Runs a producer that pushes pictures with these times, each at its time, plus `late`.
    fn produce(
        pacing: Pacing,
        fps: u32,
        times: &[f64],
        late: impl Fn(usize) -> f64,
        until: f64,
    ) -> Vec<(f64, Option<usize>)> {
        let mut pacer = Pacer::new(pacing, fps, Timestamp(0));
        pacer.follow_producer(true, Timestamp(0));
        let mut sent: Vec<(f64, Option<usize>)> = Vec::new();
        let mut last = None;
        let mut now = 0.0;
        while now < until {
            let newest = (0..times.len()).rfind(|n| times[*n] + late(*n) <= now);
            let fresh = newest.filter(|n| last != Some(*n));
            if newest.is_some() && ms(now) >= pacer.next(fresh.map(|n| ms(times[n])), false) {
                let moment = fresh.map(|n| Moment {
                    drawn: ms(times[n]),
                    arrived: ms(now),
                });
                pacer.sent(ms(now), moment, Duration::ZERO);
                sent.push((now, fresh));
                last = newest;
            }
            now += 0.1;
        }
        sent
    }

    #[test]
    fn a_producer_sets_the_pace() {
        // A film at 24 fps in a stream of 30: each picture once, at once, nothing in between.
        for pacing in [Pacing::Constant, Pacing::Live] {
            let film = every(1000.0 / 24.0, 5000.0);
            let sent = produce(pacing, 30, &film, |n| jitter(n) / 2.0, 5000.0);
            let fresh: Vec<usize> = sent.iter().filter_map(|sent| sent.1).collect();
            assert_eq!(fresh, (0..film.len()).collect::<Vec<_>>(), "{pacing:?}");
            assert_eq!(sent.len(), film.len(), "{pacing:?}");
            let late =
                (sent.iter()).map(|(at, n)| at - film[n.unwrap()] - jitter(n.unwrap()) / 2.0);
            assert!(late.fold(0.0, f64::max) < 0.15, "{pacing:?}");
        }
        // Twice as fast as the stream: every second one.
        let film = every(1000.0 / 60.0, 5000.0);
        let sent = produce(Pacing::Live, 30, &film, no_lag, 5000.0);
        let fresh: Vec<usize> = sent.iter().skip(10).filter_map(|sent| sent.1).collect();
        assert!(
            fresh.windows(2).all(|pair| pair[1] == pair[0] + 2),
            "{fresh:?}"
        );
    }

    #[test]
    fn a_silent_producer_is_repeated_and_a_new_clock_is_followed() {
        // Three pictures, then a pause, then a jump back in time.
        let times = [0.0, 40.0, 80.0, 1000.0, 1040.0];
        let late = |n| if n >= 3 { -600.0 } else { 0.0 };
        let sent = produce(Pacing::Constant, 25, &times, late, 1000.0);
        let at = |n| sent.iter().find(|sent| sent.1 == Some(n)).unwrap().0;
        let repeats: Vec<f64> = (sent.iter())
            .filter(|sent| sent.1.is_none())
            .map(|sent| sent.0.round())
            .collect();
        assert_eq!(repeats[..3], [205.0, 245.0, 285.0]);
        assert!((at(3) - 400.0).abs() < 0.2);
        assert!((at(4) - 440.0).abs() < 0.2);
    }

    #[test]
    fn live_limits_a_fast_source() {
        for (step, fps) in [(REFRESH, 30), (1000.0 / 144.0, 60), (1000.0 / 165.0, 60)] {
            let drawn = every(step, 10_000.0);
            let sent = run((Pacing::Live, fps), step, &drawn, jitter, 10_000.0).len();
            let wanted = fps as f64 * 10.0;
            let share = sent as f64 / wanted;
            assert!((0.97..1.03).contains(&share), "{step} {fps}: {sent}");
        }
    }
}
