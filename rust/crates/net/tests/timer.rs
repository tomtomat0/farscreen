//! The precise timer wakes close to the moment it was asked for.

use farscreen_net::PreciseTimer;
use farscreen_net::timer::raise_thread_priority;
use std::time::{Duration, Instant};

/// How long this thread was ready to run so far while others had the processors. The timer is not to
/// blame for that.
#[cfg(target_os = "linux")]
fn waited() -> Duration {
    let said = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap_or_default();
    let nanos = said.split(' ').nth(1).and_then(|word| word.parse().ok());
    Duration::from_nanos(nanos.unwrap_or(0))
}

#[cfg(not(target_os = "linux"))]
fn waited() -> Duration {
    Duration::ZERO
}

/// RAOP sends every 7.98 ms. Deadlines are absolute, as a pacer uses them.
#[test]
fn wakes_within_a_millisecond_at_8_ms() {
    let worker = std::thread::spawn(|| {
        raise_thread_priority().expect("a higher priority");
        let timer = PreciseTimer::new().expect("a timer");
        let step = Duration::from_micros(7980);
        let start = Instant::now();
        let mut late = Vec::new();
        for k in 1..=200u32 {
            let due = start + step * k;
            let before = waited();
            timer.sleep_until(due);
            let by = Instant::now().saturating_duration_since(due);
            late.push(by.saturating_sub(waited().saturating_sub(before)));
        }
        (timer.is_high_resolution(), late)
    });
    let (high_resolution, mut late) = worker.join().expect("the timer thread");
    late.sort();
    let at = |q: f64| late[((late.len() - 1) as f64 * q) as usize];
    let (median, p95, max) = (at(0.5), at(0.95), late[late.len() - 1]);
    println!("lateness: median {median:?}, 95% {p95:?}, max {max:?}");
    assert!(
        high_resolution,
        "Linux, and Windows from 10 1803 on, have high-resolution timers"
    );
    assert!(median < Duration::from_millis(1), "median {median:?}");
    // Other programs run on this computer too, so a few late wakes are allowed.
    assert!(p95 < Duration::from_millis(1), "95th percentile {p95:?}");
}

#[test]
fn a_past_deadline_returns_at_once() {
    let timer = PreciseTimer::new().expect("a timer");
    let start = Instant::now();
    timer.sleep_until(start - Duration::from_millis(5));
    timer.sleep(Duration::ZERO);
    assert!(start.elapsed() < Duration::from_millis(1));
}
