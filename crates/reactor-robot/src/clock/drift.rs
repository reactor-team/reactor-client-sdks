//! Warns when the stamps of a robot's tracks drift apart for longer than the
//! model can pair them across.

use std::fmt;

use crate::capture::Capture;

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

    /// Takes the stamps of `capture`: the newest frame's of each track, and the
    /// capture's own under `state` when it holds a state. Observed at the
    /// capture's stamp. Otherwise behaves as [`observe`](DriftMonitor::observe).
    pub fn observe_capture(&mut self, capture: &Capture) -> Option<DriftWarning> {
        let frames = capture
            .frames()
            .iter()
            .filter(|frame| !capture.is_past(frame))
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
    use crate::clock::Clock;
    use std::thread;
    use std::time::Duration;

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
