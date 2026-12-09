//! The robot's clock: the one time source every `capture_time_us` is read from.
//!
//! The model joins a robot's frames and state by their stamps, and checks that
//! stamps only move forward: it drops a stamp that goes back as stale, however
//! far back. So the clock that produces them must be monotonic. Wall-clock
//! time is not — NTP, a user or a daylight-saving rule can step it either way —
//! and [`Clock::now_us`] never reads it.
//!
//! Cameras and middleware that stamp frames themselves stamp them on another
//! clock: the system's wall clock, or ROS time, which is the wall clock unless
//! the node runs on simulated time. [`Clock::from_system_ns`] and
//! [`Clock::from_ros_time`] convert such a stamp to the robot's clock by its
//! age: how long before the conversion the stamp was taken, by the wall clock,
//! subtracted from the robot clock's reading at the conversion.
//!
//! Stamps that are each right on their own can still drift apart: two cameras
//! whose drivers stamp on different clocks, or a driver that stamps when a
//! frame is delivered rather than exposed. The model pairs tracks only within
//! its tolerance, so a drift beyond it starves the policy. A [`DriftMonitor`]
//! watches the stamps of each capture and warns when its tracks stay further
//! apart than the tolerance for a sustained period.

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

mod drift;

pub use drift::{DriftMonitor, DriftWarning, DEFAULT_DRIFT_SUSTAIN_US, DEFAULT_SYNC_TOLERANCE_US};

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

    /// Converts a stamp on the system's wall clock, in nanoseconds since the
    /// Unix epoch, to microseconds on this clock.
    ///
    /// Reads both clocks once and keeps the stamp's age: a stamp taken 8 ms
    /// before the call converts to 8 ms before [`now_us`](Clock::now_us).
    /// Convert a stamp as soon as it arrives. A wall-clock step (NTP, a user)
    /// between the stamp and its conversion moves the result by the size of
    /// the step; once converted, the stamp no longer depends on the wall clock.
    ///
    /// A stamp later than the wall clock's reading, from a device whose clock
    /// runs ahead, converts to the current reading: nothing is captured after
    /// it is read. A stamp from before this process's clock epoch converts to
    /// a negative value, which [`Capture::frame_at`](crate::capture::Capture::frame_at) refuses.
    pub fn from_system_ns(&self, system_ns: i64) -> i64 {
        let robot_now_us = self.now_us();
        let system_now_ns = system_now_ns();
        convert_by_age(robot_now_us, system_now_ns, i128::from(system_ns))
    }

    /// Converts a ROS time (`builtin_interfaces/Time`: whole seconds and
    /// nanoseconds) to microseconds on this clock.
    ///
    /// ROS time is the system's wall clock unless the node runs on simulated
    /// time (`use_sim_time`); a simulated time is not converted correctly, as
    /// it has no fixed relation to the wall clock. Otherwise behaves as
    /// [`from_system_ns`](Clock::from_system_ns).
    pub fn from_ros_time(&self, sec: i32, nanosec: u32) -> i64 {
        let robot_now_us = self.now_us();
        let system_now_ns = system_now_ns();
        convert_by_age(robot_now_us, system_now_ns, ros_time_ns(sec, nanosec))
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

/// Nanoseconds since the Unix epoch on the system's wall clock; negative for
/// a wall clock set before 1970.
fn system_now_ns() -> i128 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => since.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    }
}

/// A ROS time as nanoseconds since the Unix epoch.
fn ros_time_ns(sec: i32, nanosec: u32) -> i128 {
    i128::from(sec) * 1_000_000_000 + i128::from(nanosec)
}

/// The robot-clock microsecond that is as old as `stamp_ns` was on the wall
/// clock when the wall clock read `system_now_ns` and the robot clock
/// `robot_now_us`. The age is rounded to the nearest microsecond, and a stamp
/// from the future is taken as having no age.
fn convert_by_age(robot_now_us: i64, system_now_ns: i128, stamp_ns: i128) -> i64 {
    let age_ns = (system_now_ns - stamp_ns).max(0);
    let age_us = (age_ns + 500) / 1_000;
    let converted = i128::from(robot_now_us) - age_us;
    converted.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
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

    // --- Conversions -------------------------------------------------------

    const SYSTEM_NOW_NS: i128 = 1_700_000_000_123_456_789;

    #[test]
    fn a_stamp_keeps_its_age_on_the_robot_clock() {
        let stamp = SYSTEM_NOW_NS - 8_000_000; // 8 ms before
        assert_eq!(convert_by_age(50_000, SYSTEM_NOW_NS, stamp), 42_000);
    }

    #[test]
    fn a_stamp_taken_now_converts_to_now() {
        assert_eq!(convert_by_age(50_000, SYSTEM_NOW_NS, SYSTEM_NOW_NS), 50_000);
    }

    #[test]
    fn the_age_rounds_to_the_nearest_microsecond() {
        assert_eq!(
            convert_by_age(50_000, SYSTEM_NOW_NS, SYSTEM_NOW_NS - 1_499),
            49_999
        );
        assert_eq!(
            convert_by_age(50_000, SYSTEM_NOW_NS, SYSTEM_NOW_NS - 1_500),
            49_998
        );
    }

    #[test]
    fn a_stamp_from_the_future_converts_to_now() {
        let ahead = SYSTEM_NOW_NS + 3_000_000;
        assert_eq!(convert_by_age(50_000, SYSTEM_NOW_NS, ahead), 50_000);
    }

    #[test]
    fn a_stamp_older_than_the_epoch_converts_to_a_negative_value() {
        let stamp = SYSTEM_NOW_NS - 80_000_000; // 80 ms before
        assert_eq!(convert_by_age(50_000, SYSTEM_NOW_NS, stamp), -30_000);
    }

    #[test]
    fn a_stamp_far_in_the_past_saturates() {
        let stamp = -i128::from(i64::MAX) * 2_000;
        assert_eq!(convert_by_age(0, 0, stamp), i64::MIN);
    }

    #[test]
    fn ros_time_is_seconds_and_nanoseconds_since_the_unix_epoch() {
        assert_eq!(
            ros_time_ns(1_700_000_000, 123_456_789),
            1_700_000_000_123_456_789
        );
        assert_eq!(ros_time_ns(0, 0), 0);
        assert_eq!(ros_time_ns(-1, 500_000_000), -500_000_000);
    }

    fn system_ns_ago(ago: Duration) -> i64 {
        let stamp = SystemTime::now() - ago;
        let since = stamp.duration_since(UNIX_EPOCH).unwrap();
        i64::try_from(since.as_nanos()).unwrap()
    }

    #[test]
    fn from_system_ns_converts_a_wall_clock_stamp_by_its_age() {
        let clock = Clock::new();
        thread::sleep(Duration::from_millis(60));
        let before = clock.now_us();
        let converted = clock.from_system_ns(system_ns_ago(Duration::from_millis(50)));
        let after = clock.now_us();
        // The wall clock may step while the test runs; within a few ms is the
        // most that can be asked of it.
        let lower = before - 50_000 - 5_000;
        let upper = after - 50_000 + 5_000;
        assert!(
            lower <= converted && converted <= upper,
            "{lower} <= {converted} <= {upper}"
        );
    }

    #[test]
    fn from_system_ns_never_converts_past_now() {
        let clock = Clock::new();
        let ahead = system_ns_ago(Duration::ZERO) + 1_000_000_000;
        let converted = clock.from_system_ns(ahead);
        assert!(converted <= clock.now_us());
    }

    #[test]
    fn from_ros_time_matches_from_system_ns() {
        let clock = Clock::new();
        thread::sleep(Duration::from_millis(30));
        let stamp_ns = system_ns_ago(Duration::from_millis(20));
        let sec = i32::try_from(stamp_ns / 1_000_000_000).unwrap();
        let nanosec = u32::try_from(stamp_ns % 1_000_000_000).unwrap();
        let from_ros = clock.from_ros_time(sec, nanosec);
        let from_system = clock.from_system_ns(stamp_ns);
        assert!(
            (from_system - from_ros).abs() <= 5_000,
            "ros {from_ros} vs system {from_system}"
        );
    }
}
