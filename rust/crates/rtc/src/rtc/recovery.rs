//! Decides when a lost connection is repaired, when it is given up, and what to report. Pure.

use std::time::{Duration, Instant};

use serde::Serialize;

/// Waits before each ICE restart once an attempt failed; afterwards the connection counts as failed.
const RESTART_DELAYS: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];
/// Short drop-outs heal by themselves.
const DISCONNECT_GRACE: Duration = Duration::from_secs(3);
/// How long one attempt may take. Nothing else would end it: ICE here never reports a failure.
const ATTEMPT: Duration = Duration::from_secs(8);

/// Same values as the `rtcState` event in src/shared/engine.ts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RtcState {
    New,
    Connecting,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

/// What ICE and DTLS say about the path to the other side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Path {
    Checking,
    Up,
    Down,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Report(RtcState),
    RestartIce,
}

pub(crate) struct Recovery {
    reported: RtcState,
    path: Path,
    restarts: usize,
    due: Option<(Instant, Due)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Due {
    Restart,
    AttemptEnds,
    /// The path was up and is being checked again, without any sign that it is gone.
    Doubt,
}

impl Recovery {
    pub fn new() -> Self {
        Self {
            reported: RtcState::New,
            path: Path::Checking,
            restarts: 0,
            due: None,
        }
    }

    pub fn state(&self) -> RtcState {
        self.reported
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.due.map(|(at, _)| at)
    }

    /// The other side answered an offer, so the path is being looked for now.
    pub fn answered(&mut self, now: Instant) -> Option<Step> {
        if self.reported == RtcState::New {
            self.due = Some((now + ATTEMPT, Due::AttemptEnds));
            return self.report(RtcState::Connecting);
        }
        None
    }

    pub fn path(&mut self, path: Path, now: Instant) -> Option<Step> {
        if self.over() || path == self.path {
            return None;
        }
        let was_up = std::mem::replace(&mut self.path, path) == Path::Up;
        match path {
            Path::Up => {
                self.due = None;
                self.restarts = 0;
                self.report(RtcState::Connected)
            }
            Path::Down if was_up || matches!(self.due, Some((_, Due::Doubt))) => {
                self.due = Some((now + DISCONNECT_GRACE, Due::Restart));
                self.report(RtcState::Disconnected)
            }
            Path::Checking if was_up => {
                self.due = Some((now + DISCONNECT_GRACE, Due::Doubt));
                None
            }
            // Candidates still arrive while connecting, so the attempt goes on until its end.
            _ => None,
        }
    }

    /// Call when `deadline` has passed. Call again until it returns None.
    pub fn tick(&mut self, now: Instant) -> Option<Step> {
        let (at, due) = self.due?;
        if now < at || self.over() {
            return None;
        }
        match due {
            Due::Restart => {
                self.restarts += 1;
                self.due = Some((now + ATTEMPT, Due::AttemptEnds));
                Some(Step::RestartIce)
            }
            Due::Doubt => {
                self.due = Some((now, Due::Restart));
                self.report(RtcState::Disconnected)
            }
            Due::AttemptEnds => match RESTART_DELAYS.get(self.restarts) {
                Some(delay) => {
                    self.due = Some((now + *delay, Due::Restart));
                    self.report(RtcState::Disconnected) // not final yet
                }
                None => {
                    self.due = None;
                    self.report(RtcState::Failed)
                }
            },
        }
    }

    /// The connection is over for good: the other side ended it, or it broke beyond repair.
    pub fn finish(&mut self, state: RtcState) -> Option<Step> {
        if self.over() {
            return None;
        }
        self.due = None;
        self.report(state)
    }

    pub fn over(&self) -> bool {
        matches!(self.reported, RtcState::Failed | RtcState::Closed)
    }

    fn report(&mut self, state: RtcState) -> Option<Step> {
        if state == self.reported {
            return None;
        }
        self.reported = state;
        Some(Step::Report(state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    fn connected(t: Instant) -> Recovery {
        let mut r = Recovery::new();
        assert_eq!(r.answered(t), Some(Step::Report(RtcState::Connecting)));
        assert_eq!(r.path(Path::Up, t), Some(Step::Report(RtcState::Connected)));
        assert_eq!(r.deadline(), None);
        r
    }

    /// Every step until nothing is due any more, with the time since `from`.
    fn run(r: &mut Recovery, from: Instant) -> Vec<(u64, Step)> {
        let mut steps = Vec::new();
        while let Some(at) = r.deadline() {
            if let Some(step) = r.tick(at) {
                steps.push(((at - from).as_secs(), step));
            }
        }
        steps
    }

    #[test]
    fn an_unanswered_first_offer_is_never_given_up() {
        let mut r = Recovery::new();
        assert_eq!(r.path(Path::Checking, Instant::now()), None);
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn restarts_after_the_grace_and_fails_after_four_attempts() {
        let t = Instant::now();
        let mut r = connected(t);
        assert_eq!(
            r.path(Path::Down, t),
            Some(Step::Report(RtcState::Disconnected))
        );
        let restart = Step::RestartIce;
        assert_eq!(
            run(&mut r, t),
            vec![
                (3, Step::RestartIce),
                (3 + 8 + 2, Step::RestartIce),
                (13 + 8 + 4, Step::RestartIce),
                (25 + 8 + 8, restart),
                (41 + 8, Step::Report(RtcState::Failed)),
            ]
        );
        assert_eq!(r.path(Path::Up, t + 60 * S), None, "failed is final");
    }

    #[test]
    fn a_short_drop_out_needs_no_restart() {
        let t = Instant::now();
        let mut r = connected(t);
        r.path(Path::Down, t);
        assert_eq!(r.tick(t + S), None);
        assert_eq!(r.path(Path::Checking, t + S), None);
        assert_eq!(
            r.path(Path::Up, t + 2 * S),
            Some(Step::Report(RtcState::Connected))
        );
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn success_resets_the_attempts() {
        let t = Instant::now();
        let mut r = connected(t);
        for round in 0..6 {
            let at = t + 10 * S * round;
            assert_eq!(
                r.path(Path::Down, at),
                Some(Step::Report(RtcState::Disconnected))
            );
            assert_eq!(r.tick(at + 3 * S), Some(Step::RestartIce));
            assert_eq!(
                r.path(Path::Up, at + 4 * S),
                Some(Step::Report(RtcState::Connected))
            );
        }
    }

    #[test]
    fn checking_again_is_only_reported_when_it_lasts() {
        let t = Instant::now();
        let mut r = connected(t);
        assert_eq!(r.path(Path::Checking, t), None);
        assert_eq!(r.path(Path::Up, t + S), None, "still reported as connected");
        assert_eq!(r.path(Path::Checking, t + 2 * S), None);
        assert_eq!(
            r.tick(t + 5 * S),
            Some(Step::Report(RtcState::Disconnected))
        );
        assert_eq!(r.tick(t + 5 * S), Some(Step::RestartIce));
    }

    #[test]
    fn a_first_connection_that_finds_no_path_is_retried_at_once() {
        let t = Instant::now();
        let mut r = Recovery::new();
        r.answered(t);
        assert_eq!(r.path(Path::Down, t + S), None);
        assert_eq!(
            r.tick(t + 8 * S),
            Some(Step::Report(RtcState::Disconnected))
        );
        assert_eq!(r.tick(t + 8 * S), Some(Step::RestartIce));
    }

    #[test]
    fn the_end_is_reported_once() {
        let mut r = connected(Instant::now());
        assert_eq!(
            r.finish(RtcState::Closed),
            Some(Step::Report(RtcState::Closed))
        );
        assert_eq!(r.finish(RtcState::Failed), None);
    }
}
