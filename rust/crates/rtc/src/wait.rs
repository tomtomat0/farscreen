//! Waiting for "something happened" or "it is time" with sub-millisecond precision.

#[cfg_attr(windows, path = "wait/windows.rs")]
#[cfg_attr(target_os = "linux", path = "wait/linux.rs")]
mod system;

pub(crate) use system::{Event, Timer, wait};

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn the_timer_is_precise_and_the_event_is_remembered() {
        let (event, timer) = (Event::new().unwrap(), Timer::new().unwrap());
        let start = Instant::now();
        for i in 1..=20u32 {
            assert!(!wait(
                &event,
                &timer,
                Some(start + Duration::from_millis(2) * i)
            ));
        }
        let took = start.elapsed();
        assert!(took >= Duration::from_micros(39_900), "{took:?}");
        // With the plain system tick this would take over 300 ms.
        assert!(took < Duration::from_millis(120), "{took:?}");
        event.set();
        assert!(wait(
            &event,
            &timer,
            Some(Instant::now() + Duration::from_secs(5))
        ));
        assert!(!wait(&event, &timer, Some(Instant::now())));
    }
}
