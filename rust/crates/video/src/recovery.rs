//! What to do after an encoder has failed. Pure, so it can be tested without breaking a driver.

use std::time::Duration;

use crate::clock::Timestamp;

/// Pauses before an encoder that used to work is opened again. Together almost eight seconds: a
/// driver update, docking or waking up can keep a graphics card away that long.
const PAUSES: [Duration; 5] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// When there is nothing else to change to, go on trying this often and this long.
const LAST_PAUSE: Duration = Duration::from_secs(10);
const LAST_RESORT: Duration = Duration::from_secs(120);
/// The same where the computer is too busy, which passes by itself.
const BUSY: Duration = Duration::from_secs(600);
/// Failures further apart than this have nothing to do with each other.
const FORGIVE: Duration = Duration::from_secs(60);
/// When to look whether a graphics card that was given up is back. Every attempt costs a few
/// handles inside Intel's driver, so the pauses double.
const COMEBACK: Duration = Duration::from_secs(30);
const COMEBACK_MAX: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Open the same encoder again after this pause.
    Again(Duration),
    /// Go on with the next encoder.
    Next,
    /// All encoders had their turn; begin with the first one again after this pause.
    StartOver(Duration),
    GiveUp,
}

/// What is known about the encoder that failed and about the others.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Situation {
    /// This encoder has produced pictures in this pipeline.
    pub worked: bool,
    /// Any encoder has.
    pub any_worked: bool,
    /// There is another one to try.
    pub others: bool,
    /// It failed because the computer is too busy.
    pub busy: bool,
}

#[derive(Debug)]
pub(crate) struct Recovery {
    attempts: usize,
    /// First and last failure of the current series.
    series: Option<(Timestamp, Timestamp)>,
    comeback: Duration,
}

impl Default for Recovery {
    fn default() -> Self {
        Self {
            attempts: 0,
            series: None,
            comeback: COMEBACK,
        }
    }
}

impl Recovery {
    pub fn failed(&mut self, now: Timestamp, situation: Situation) -> Plan {
        let first = match self.series {
            Some((first, last)) if now.since(last) <= FORGIVE => first,
            _ => {
                self.attempts = 0;
                now
            }
        };
        self.series = Some((first, now));
        if situation.worked
            && let Some(pause) = PAUSES.get(self.attempts)
        {
            self.attempts += 1;
            return Plan::Again(*pause);
        }
        if situation.others {
            self.attempts = 0;
            return Plan::Next;
        }
        let limit = if situation.busy { BUSY } else { LAST_RESORT };
        if situation.any_worked && now.since(first) < limit {
            self.attempts = 0;
            return Plan::StartOver(LAST_PAUSE);
        }
        Plan::GiveUp
    }

    /// The pause before the next look at a graphics card that was given up.
    pub fn next_comeback(&mut self) -> Duration {
        let pause = self.comeback;
        self.comeback = (pause * 2).min(COMEBACK_MAX);
        pause
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKED: Situation = Situation {
        worked: true,
        any_worked: true,
        others: true,
        busy: false,
    };

    fn at(ms: u64) -> Timestamp {
        Timestamp(0) + Duration::from_millis(ms)
    }

    /// Fails whenever it is asked to try again, and returns when it did.
    fn run(recovery: &mut Recovery, situation: Situation, mut now: u64) -> (Vec<u64>, Plan) {
        let mut tries = Vec::new();
        loop {
            match recovery.failed(at(now), situation) {
                Plan::Again(pause) | Plan::StartOver(pause) => now += pause.as_millis() as u64,
                end => return (tries, end),
            }
            tries.push(now);
        }
    }

    #[test]
    fn an_encoder_that_worked_gets_several_seconds() {
        let (tries, end) = run(&mut Recovery::default(), WORKED, 0);
        assert_eq!(tries, [250, 750, 1750, 3750, 7750]);
        assert_eq!(end, Plan::Next);
    }

    #[test]
    fn one_that_never_worked_is_skipped_at_once() {
        let mut recovery = Recovery::default();
        let new = Situation {
            worked: false,
            any_worked: false,
            others: true,
            busy: false,
        };
        assert_eq!(recovery.failed(at(0), new), Plan::Next);
        let last = Situation {
            others: false,
            ..new
        };
        assert_eq!(recovery.failed(at(10), last), Plan::GiveUp);
    }

    #[test]
    fn without_an_alternative_it_goes_on_for_two_minutes() {
        let alone = Situation {
            others: false,
            ..WORKED
        };
        let (tries, end) = run(&mut Recovery::default(), alone, 0);
        assert_eq!(end, Plan::GiveUp);
        let last = *tries.last().unwrap();
        assert!((120_000..140_000).contains(&last), "{last}");
        // A computer that is too busy gets more time, but not a start.
        let busy = Situation {
            busy: true,
            ..alone
        };
        let (tries, _) = run(&mut Recovery::default(), busy, 0);
        let last = *tries.last().unwrap();
        assert!((600_000..620_000).contains(&last), "{last}");
        let start = Situation {
            worked: false,
            any_worked: false,
            ..busy
        };
        assert_eq!(Recovery::default().failed(at(0), start), Plan::GiveUp);
    }

    #[test]
    fn old_failures_are_forgiven() {
        let mut recovery = Recovery::default();
        for minute in 0..20 {
            let plan = recovery.failed(at(minute * 61_000), WORKED);
            assert_eq!(plan, Plan::Again(PAUSES[0]));
        }
        // Five within a minute are too many, even if it worked in between.
        let mut recovery = Recovery::default();
        let plans: Vec<Plan> = (0..6)
            .map(|n| recovery.failed(at(n * 10_000), WORKED))
            .collect();
        assert_eq!(plans[5], Plan::Next);
        assert!(plans[..5].iter().all(|plan| matches!(plan, Plan::Again(_))));
    }

    #[test]
    fn comebacks_become_rare() {
        let mut recovery = Recovery::default();
        let pauses: Vec<u64> = (0..7).map(|_| recovery.next_comeback().as_secs()).collect();
        assert_eq!(pauses, [30, 60, 120, 240, 480, 600, 600]);
    }
}
