//! The robot's clock: the one time source every `capture_time_us` is read from.
//!
//! The model joins a robot's frames and state by their stamps, and checks that
//! stamps only move forward: it drops a stamp that goes back as stale, however
//! far back. So the clock that produces them must be monotonic. Wall-clock
//! time is not — NTP, a user or a daylight-saving rule can step it either way —
//! and [`Clock`] never reads it.

use std::sync::OnceLock;
use std::time::Instant;

/// The instant every [`Clock`] in this process counts from.
static EPOCH: OnceLock<Instant> = OnceLock::new();

/// A monotonic clock in microseconds.
///
/// Readings come from the operating system's monotonic clock (`Instant`:
/// `CLOCK_MONOTONIC` on Linux and Android, `mach_absolute_time` on Apple
/// platforms, `QueryPerformanceCounter` on Windows), which NTP and changes to
/// the system time do not move backward. Two readings in a row, on one thread
/// or on threads ordered by a synchronizing operation, never decrease.
///
/// Every `Clock` in a process shares one epoch: the first time any of them is
/// created or read. Readings from different `Clock` values are therefore
/// comparable, and a `Clock` is free to copy. The epoch is not shared across
/// processes, so a robot process that restarts starts again near zero. It
/// connects again, and the model starts over when the robot leaves.
///
/// Readings are only meaningful relative to one another. They are not
/// wall-clock time and cannot be converted to it.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    _private: (),
}

impl Clock {
    /// Returns a clock, fixing the process-wide epoch if no clock has yet.
    pub fn new() -> Self {
        epoch();
        Self { _private: () }
    }

    /// Microseconds elapsed since the process-wide epoch.
    ///
    /// Never negative, and never smaller than an earlier reading. Saturates at
    /// `i64::MAX`, which is about 292,000 years away.
    pub fn now_us(&self) -> i64 {
        let elapsed = epoch().elapsed();
        i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
    }
}

impl Default for Clock {
    /// Same as [`Clock::new`]: fixes the process-wide epoch if no clock has yet.
    fn default() -> Self {
        Self::new()
    }
}

fn epoch() -> Instant {
    *EPOCH.get_or_init(Instant::now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn two_readings_in_a_row_never_decrease() {
        let clock = Clock::new();
        let mut previous = clock.now_us();
        for _ in 0..100_000 {
            let now = clock.now_us();
            assert!(now >= previous, "clock went back: {previous} -> {now}");
            previous = now;
        }
    }

    #[test]
    fn default_is_new() {
        let clock = Clock::default();
        assert!(EPOCH.get().is_some(), "Clock::default() fixes the epoch");
        assert!(clock.now_us() >= 0);
    }

    #[test]
    fn readings_are_never_negative() {
        assert!(Clock::new().now_us() >= 0);
    }

    #[test]
    fn advances_by_the_time_that_passed() {
        let clock = Clock::new();
        let before = clock.now_us();
        thread::sleep(Duration::from_millis(20));
        let after = clock.now_us();
        // A sleep lasts at least as long as asked; it may last longer.
        assert!(
            after - before >= 20_000,
            "20 ms sleep advanced the clock by {} us",
            after - before
        );
    }

    #[test]
    fn clocks_share_one_epoch() {
        let first = Clock::new();
        let a = first.now_us();
        let second = Clock::new();
        let b = second.now_us();
        let c = first.now_us();
        assert!(a <= b && b <= c, "readings out of order: {a}, {b}, {c}");
    }

    #[test]
    fn readings_ordered_across_threads_never_decrease() {
        // Each thread reads after the barrier, so every reading is ordered
        // after `before`, and the main thread's `after` after all of them.
        let clock = Clock::new();
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads + 1));
        let before = clock.now_us();
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    let mut previous = clock.now_us();
                    for _ in 0..10_000 {
                        let now = clock.now_us();
                        assert!(now >= previous, "clock went back: {previous} -> {now}");
                        previous = now;
                    }
                    previous
                })
            })
            .collect();
        barrier.wait();
        let lasts: Vec<i64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let after = clock.now_us();
        for last in lasts {
            assert!(
                before <= last && last <= after,
                "{before} <= {last} <= {after}"
            );
        }
    }
}
