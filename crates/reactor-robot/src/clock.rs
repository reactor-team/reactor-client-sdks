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

use std::fmt;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::capture::Capture;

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
    /// a negative value, which [`Capture::frame_at`] refuses.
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

/// The model's default `sync_tolerance_ms`, in microseconds: how far apart the
/// stamps of two tracks may be and still be paired.
pub const DEFAULT_SYNC_TOLERANCE_US: i64 = 5_000;

/// How long tracks must stay apart beyond the tolerance before a
/// [`DriftMonitor`] warns, by default: one second.
pub const DEFAULT_DRIFT_SUSTAIN_US: i64 = 1_000_000;

/// Two tracks that stayed further apart than the model's tolerance for a
/// sustained period, as a [`DriftMonitor`] reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftWarning {
    /// The track with the earliest stamp in the capture that raised the
    /// warning.
    pub earliest_track: String,
    /// The track with the latest stamp in that capture.
    pub latest_track: String,
    /// How far apart the two stamps are, in microseconds.
    pub spread_us: i64,
    /// The tolerance that was exceeded, in microseconds.
    pub tolerance_us: i64,
    /// How long the tracks have been further apart than the tolerance, in
    /// microseconds on the robot's clock.
    pub sustained_us: i64,
}

impl fmt::Display for DriftWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "tracks {:?} and {:?} are {} us apart, beyond the model's tolerance of {} us, \
             and have been for {} us; the model cannot pair them, check how each is stamped",
            self.earliest_track,
            self.latest_track,
            self.spread_us,
            self.tolerance_us,
            self.sustained_us
        )
    }
}

/// Warns when the tracks of a robot's captures drift apart beyond the model's
/// tolerance for a sustained period.
///
/// Fed once per capture with the stamps of its tracks, by
/// [`observe`](DriftMonitor::observe) or
/// [`observe_capture`](DriftMonitor::observe_capture). A capture whose
/// earliest and latest stamps are further apart than `tolerance_us` is
/// drifting; one that is within it ends the drift. Once captures have been
/// drifting, without a break, for `sustain_us` on the robot's clock, the
/// monitor logs a warning and returns it, once: it warns again only after a
/// capture within the tolerance and a new sustained drift. A single late
/// frame, or a burst shorter than `sustain_us`, never warns.
///
/// A capture with fewer than two stamps tells nothing about drift and leaves
/// the monitor as it was.
#[derive(Debug, Clone)]
pub struct DriftMonitor {
    tolerance_us: i64,
    sustain_us: i64,
    drifting_since_us: Option<i64>,
    warned: bool,
}

impl Default for DriftMonitor {
    /// A monitor with the model's default tolerance and a one-second sustain.
    fn default() -> Self {
        Self::new(DEFAULT_SYNC_TOLERANCE_US, DEFAULT_DRIFT_SUSTAIN_US)
    }
}

impl DriftMonitor {
    /// A monitor that warns when tracks stay more than `tolerance_us` apart
    /// for at least `sustain_us`.
    ///
    /// Pass the model's `sync_tolerance_ms` times 1000 as `tolerance_us`.
    /// Negative values are taken as zero.
    pub fn new(tolerance_us: i64, sustain_us: i64) -> Self {
        Self {
            tolerance_us: tolerance_us.max(0),
            sustain_us: sustain_us.max(0),
            drifting_since_us: None,
            warned: false,
        }
    }

    /// The tolerance, in microseconds.
    pub fn tolerance_us(&self) -> i64 {
        self.tolerance_us
    }

    /// How long a drift must last before a warning, in microseconds.
    pub fn sustain_us(&self) -> i64 {
        self.sustain_us
    }

    /// Whether the last capture with two stamps or more was drifting.
    pub fn is_drifting(&self) -> bool {
        self.drifting_since_us.is_some()
    }

    /// Takes the stamps of one capture, `(track, capture_time_us)`, observed
    /// at `at_us` on the robot's clock (the capture's own stamp will do).
    ///
    /// Returns the warning, also logged, when this capture makes a drift
    /// sustained; `None` otherwise.
    pub fn observe<'a, I>(&mut self, at_us: i64, stamps: I) -> Option<DriftWarning>
    where
        I: IntoIterator<Item = (&'a str, i64)>,
    {
        let mut stamps = stamps.into_iter();
        let first = stamps.next()?;
        let mut earliest = first;
        let mut latest = first;
        let mut count = 1;
        for stamp in stamps {
            count += 1;
            if stamp.1 < earliest.1 {
                earliest = stamp;
            }
            if stamp.1 > latest.1 {
                latest = stamp;
            }
        }
        if count < 2 {
            return None;
        }
        let spread_us = latest.1.saturating_sub(earliest.1);
        if spread_us <= self.tolerance_us {
            if self.warned {
                log::info!(
                    "tracks are back within the model's tolerance of {} us",
                    self.tolerance_us
                );
            }
            self.drifting_since_us = None;
            self.warned = false;
            return None;
        }
        let since = *self.drifting_since_us.get_or_insert(at_us);
        let sustained_us = at_us.saturating_sub(since).max(0);
        if self.warned || sustained_us < self.sustain_us {
            return None;
        }
        self.warned = true;
        let warning = DriftWarning {
            earliest_track: earliest.0.to_owned(),
            latest_track: latest.0.to_owned(),
            spread_us,
            tolerance_us: self.tolerance_us,
            sustained_us,
        };
        log::warn!("{warning}");
        Some(warning)
    }

    /// Takes the stamps of `capture`: each frame's under its track, and the
    /// capture's own under `state` when it holds a state. Observed at the
    /// capture's stamp. Otherwise behaves as [`observe`](DriftMonitor::observe).
    pub fn observe_capture(&mut self, capture: &Capture) -> Option<DriftWarning> {
        let frames = capture
            .frames()
            .iter()
            .map(|frame| (frame.track.as_str(), frame.capture_time_us));
        let state = capture
            .captured_state()
            .map(|_| ("state", capture.capture_time_us()));
        self.observe(capture.capture_time_us(), frames.chain(state))
    }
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

    // --- Drift -------------------------------------------------------------

    fn spread(monitor: &mut DriftMonitor, at_us: i64, apart_us: i64) -> Option<DriftWarning> {
        monitor.observe(at_us, [("scene", at_us), ("wrist", at_us + apart_us)])
    }

    #[test]
    fn tracks_within_the_tolerance_never_warn() {
        let mut monitor = DriftMonitor::new(5_000, 1_000_000);
        for i in 0..1_000 {
            assert_eq!(spread(&mut monitor, i * 33_000, 5_000), None);
        }
        assert!(!monitor.is_drifting());
    }

    #[test]
    fn a_drift_shorter_than_the_sustain_never_warns() {
        let mut monitor = DriftMonitor::new(5_000, 1_000_000);
        // 900 ms of drift, then one capture back within the tolerance.
        for i in 0..=30 {
            assert_eq!(spread(&mut monitor, i * 30_000, 8_000), None);
        }
        assert_eq!(spread(&mut monitor, 930_000, 1_000), None);
        // The drift starts over: another 900 ms does not add up to a second.
        for i in 32..=62 {
            assert_eq!(spread(&mut monitor, i * 30_000, 8_000), None);
        }
    }

    #[test]
    fn a_single_late_frame_never_warns() {
        let mut monitor = DriftMonitor::new(5_000, 1_000_000);
        for i in 0..100 {
            let apart = if i == 50 { 40_000 } else { 0 };
            assert_eq!(spread(&mut monitor, i * 33_000, apart), None);
        }
    }

    #[test]
    fn a_sustained_drift_warns_once_when_it_reaches_the_sustain() {
        let mut monitor = DriftMonitor::new(5_000, 1_000_000);
        let mut warnings = Vec::new();
        for i in 0..=100 {
            if let Some(warning) = spread(&mut monitor, 2_000_000 + i * 50_000, 12_000) {
                warnings.push((i, warning));
            }
        }
        assert_eq!(
            warnings,
            vec![(
                20,
                DriftWarning {
                    earliest_track: "scene".into(),
                    latest_track: "wrist".into(),
                    spread_us: 12_000,
                    tolerance_us: 5_000,
                    sustained_us: 1_000_000,
                }
            )]
        );
        assert!(monitor.is_drifting());
    }

    #[test]
    fn warns_again_after_recovering_and_drifting_again() {
        let mut monitor = DriftMonitor::new(5_000, 100_000);
        assert_eq!(spread(&mut monitor, 0, 6_000), None);
        assert!(spread(&mut monitor, 100_000, 6_000).is_some());
        assert_eq!(spread(&mut monitor, 200_000, 6_000), None);
        assert_eq!(spread(&mut monitor, 300_000, 0), None);
        assert!(!monitor.is_drifting());
        assert_eq!(spread(&mut monitor, 400_000, 6_000), None);
        let again = spread(&mut monitor, 500_000, 6_000).expect("a second drift warns");
        assert_eq!(again.sustained_us, 100_000);
    }

    #[test]
    fn names_the_earliest_and_latest_of_many_tracks() {
        let warning = DriftMonitor::new(5_000, 0)
            .observe(
                50_000,
                [
                    ("left", 50_000),
                    ("scene", 44_000),
                    ("right", 57_000),
                    ("state", 50_000),
                ],
            )
            .expect("13 ms apart warns with no sustain");
        assert_eq!(warning.earliest_track, "scene");
        assert_eq!(warning.latest_track, "right");
        assert_eq!(warning.spread_us, 13_000);
    }

    #[test]
    fn fewer_than_two_stamps_leave_the_monitor_as_it_was() {
        let mut monitor = DriftMonitor::new(5_000, 100_000);
        assert_eq!(spread(&mut monitor, 0, 9_000), None);
        assert_eq!(monitor.observe(50_000, [("scene", 50_000)]), None);
        assert_eq!(monitor.observe(60_000, std::iter::empty()), None);
        assert!(monitor.is_drifting());
        assert!(spread(&mut monitor, 100_000, 9_000).is_some());
    }

    #[test]
    fn observe_capture_compares_each_frame_and_the_state() {
        let clock = Clock::new();
        let mut monitor = DriftMonitor::new(5_000, 0);
        let pixels = [0u8; 3];
        // Far enough past the epoch for a stamp 20 ms before the capture.
        thread::sleep(Duration::from_millis(25));
        let mut capture = Capture::new(&clock);
        let stamp = capture.capture_time_us() - 20_000;
        capture
            .frame_at("scene", crate::capture::Image::rgb8(1, 1, &pixels), stamp)
            .unwrap();
        capture.state(serde_json::json!({"joints": [0.0]})).unwrap();
        let warning = monitor
            .observe_capture(&capture)
            .expect("frame 20 ms early");
        assert_eq!(warning.earliest_track, "scene");
        assert_eq!(warning.latest_track, "state");

        let mut aligned = Capture::new(&clock);
        aligned
            .frame("scene", crate::capture::Image::rgb8(1, 1, &pixels))
            .unwrap();
        aligned.state(serde_json::json!({})).unwrap();
        assert_eq!(monitor.observe_capture(&aligned), None);
        assert!(!monitor.is_drifting());
    }

    #[test]
    fn the_default_uses_the_models_default_tolerance() {
        let monitor = DriftMonitor::default();
        assert_eq!(monitor.tolerance_us(), 5_000);
        assert_eq!(monitor.sustain_us(), 1_000_000);
    }
}
