//! The offset between the robot's clock and the runtime's, measured over the
//! data channel, for the model's latency figures.
//!
//! A capture is stamped on the robot's [`Clock`]; its actions leave the
//! runtime on the runtime's clock. The two clocks count from unrelated
//! epochs, so the model can only tell how long a capture took to become
//! actions once it knows the offset between them. The robot measures it and
//! reports it with the built-in `clock_offset` command, `{offset_us}`: the
//! runtime's clock minus the robot's, in microseconds. The model then fills
//! `clock_offset_us` and the `capture_to_action_*` latencies of its
//! `robot_status` ([`status`](crate::status)).
//!
//! The measure is a round trip: the robot reads its clock, sends
//! `get_robot_status`, and reads its clock again when the reply arrives. The
//! reply's `runtime_time_us` was written somewhere in between, so the offset
//! is `runtime_time_us` minus the midpoint of the two readings, off by at
//! most half the round trip. The round trip with the shortest time bounds the
//! offset the tightest and is the least touched by queueing, so of several,
//! [`ClockOffsetEstimator`] keeps that one.
//!
//! The offset serves the model's metrics only. Stamps are never corrected by
//! it: the model pairs frames and state, and the robot plays actions, by the
//! robot's clock alone.

use std::collections::VecDeque;

use reactor_core::reactor::Reactor;
use serde_json::json;

use crate::clock::Clock;
use crate::join_role::{send_allowed, CommandError, Joined};
use crate::status::{RobotStatus, StatusError, GET_ROBOT_STATUS};

/// The built-in command a robot reports its clock offset with.
pub const CLOCK_OFFSET: &str = "clock_offset";

/// How many round trips one measure takes.
pub const OFFSET_ROUNDS: usize = 8;

/// How many of the newest round trips a [`ClockOffsetEstimator`] keeps.
pub const OFFSET_WINDOW: usize = 32;

/// One round trip to the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OffsetSample {
    /// The robot's clock when `get_robot_status` was sent, in microseconds.
    pub sent_us: i64,
    /// The runtime's clock when it wrote the reply, in microseconds.
    pub runtime_time_us: i64,
    /// The robot's clock when the reply arrived, in microseconds.
    pub received_us: i64,
}

impl OffsetSample {
    /// Microseconds from sending the request to receiving the reply.
    pub fn rtt_us(&self) -> i64 {
        self.received_us - self.sent_us
    }

    /// The runtime's clock minus the robot's, taking the reply as written
    /// halfway through the round trip.
    pub fn offset_us(&self) -> i64 {
        self.runtime_time_us - (self.sent_us + self.rtt_us() / 2)
    }
}

/// The offset between the robot's clock and the runtime's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockOffset {
    /// The runtime's clock minus the robot's, in microseconds.
    pub offset_us: i64,
    /// The round trip the offset came from, in microseconds.
    pub rtt_us: i64,
    /// How far off the offset can be, in microseconds: half the round trip.
    pub uncertainty_us: i64,
    /// How many round trips it was chosen from.
    pub samples: usize,
}

impl ClockOffset {
    /// `robot_us`, a reading of the robot's clock, on the runtime's clock.
    pub fn to_runtime_us(&self, robot_us: i64) -> i64 {
        robot_us + self.offset_us
    }

    /// `runtime_us`, a reading of the runtime's clock, on the robot's clock.
    pub fn to_robot_us(&self, runtime_us: i64) -> i64 {
        runtime_us - self.offset_us
    }
}

/// The newest round trips to the runtime, and the offset of the shortest.
///
/// A round trip whose reply arrived before its request was sent, which a
/// clock that is not the robot's would give, is ignored.
#[derive(Debug, Clone)]
pub struct ClockOffsetEstimator {
    samples: VecDeque<OffsetSample>,
    window: usize,
}

impl Default for ClockOffsetEstimator {
    fn default() -> Self {
        Self::new(OFFSET_WINDOW)
    }
}

impl ClockOffsetEstimator {
    /// An estimator that keeps the newest `window` round trips, at least one.
    pub fn new(window: usize) -> Self {
        let window = window.max(1);
        Self {
            samples: VecDeque::with_capacity(window),
            window,
        }
    }

    /// Adds a round trip, dropping the oldest when `window` are kept.
    /// Returns whether it was kept.
    pub fn add(&mut self, sample: OffsetSample) -> bool {
        if sample.rtt_us() < 0 {
            return false;
        }
        if self.samples.len() == self.window {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        true
    }

    /// The offset of the shortest round trip kept, the newest of those
    /// equally short; `None` before one is kept.
    pub fn estimate(&self) -> Option<ClockOffset> {
        let best = self.samples.iter().rev().min_by_key(|s| s.rtt_us())?;
        Some(ClockOffset {
            offset_us: best.offset_us(),
            rtt_us: best.rtt_us(),
            uncertainty_us: (best.rtt_us() + 1) / 2,
            samples: self.samples.len(),
        })
    }

    /// Drops every round trip.
    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Why the clock offset was not measured or not reported.
#[derive(Debug, thiserror::Error)]
pub enum ClockOffsetError {
    /// A `get_robot_status` or the `clock_offset` report was not sent, or
    /// the model refused it.
    #[error(transparent)]
    Command(#[from] CommandError),
    /// The model answered `get_robot_status` with no `robot_status`.
    #[error("get_robot_status was answered with {0}")]
    NoStatus(String),
    /// The model's `robot_status` could not be read.
    #[error(transparent)]
    Status(#[from] StatusError),
    /// No round trip was usable.
    #[error("no round trip to measure the clock offset from")]
    NoSample,
}

/// Measures the offset of `clock` to the runtime over `rounds` round trips
/// of `get_robot_status` on `reactor`'s session, one after the other.
///
/// # Errors
///
/// [`ClockOffsetError`] as soon as one round trip fails; the others are not
/// tried.
pub(crate) async fn measure(
    reactor: &Reactor,
    clock: &Clock,
    joined: Option<Joined>,
    rounds: usize,
) -> Result<ClockOffset, ClockOffsetError> {
    let mut estimator = ClockOffsetEstimator::new(rounds);
    for _ in 0..rounds {
        let sent_us = clock.now_us();
        let reply = send_allowed(reactor, joined.clone(), GET_ROBOT_STATUS, json!({})).await?;
        let received_us = clock.now_us();
        let reply = reply.ok_or_else(|| ClockOffsetError::NoStatus("no reply".into()))?;
        let status = RobotStatus::parse_message(&reply)
            .ok_or_else(|| ClockOffsetError::NoStatus(reply.to_string()))??;
        estimator.add(OffsetSample {
            sent_us,
            runtime_time_us: status.runtime_time_us,
            received_us,
        });
    }
    estimator.estimate().ok_or(ClockOffsetError::NoSample)
}

/// Reports `offset` to the model with `clock_offset`.
///
/// # Errors
///
/// [`ClockOffsetError::Command`] when the role may not send it, or the model
/// refused it.
pub(crate) async fn report(
    reactor: &Reactor,
    joined: Option<Joined>,
    offset: &ClockOffset,
) -> Result<(), ClockOffsetError> {
    send_allowed(
        reactor,
        joined,
        CLOCK_OFFSET,
        json!({ "offset_us": offset.offset_us }),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A network between a robot and a runtime whose clock runs `offset_us`
    /// ahead, each way taking a base delay plus a jitter drawn from a fixed
    /// sequence, so runs are reproducible.
    struct Network {
        offset_us: i64,
        base_us: i64,
        jitter_us: i64,
        seed: u64,
        now_us: i64,
    }

    impl Network {
        fn new(offset_us: i64, base_us: i64, jitter_us: i64) -> Self {
            Self {
                offset_us,
                base_us,
                jitter_us,
                seed: 0x2545_f491_4f6c_dd1d,
                now_us: 1_000_000,
            }
        }

        fn jitter(&mut self) -> i64 {
            // xorshift64: a fixed pseudo-random sequence, no dependency.
            self.seed ^= self.seed << 13;
            self.seed ^= self.seed >> 7;
            self.seed ^= self.seed << 17;
            (self.seed % (self.jitter_us as u64 + 1)) as i64
        }

        /// One round trip, then a pause before the next.
        fn round_trip(&mut self) -> OffsetSample {
            let sent_us = self.now_us;
            let there = self.base_us + self.jitter();
            let back = self.base_us + self.jitter();
            let sample = OffsetSample {
                sent_us,
                runtime_time_us: sent_us + there + self.offset_us,
                received_us: sent_us + there + back,
            };
            self.now_us = sample.received_us + 10_000;
            sample
        }
    }

    #[test]
    fn a_symmetric_round_trip_gives_the_exact_offset() {
        let sample = OffsetSample {
            sent_us: 1_000,
            runtime_time_us: 51_500,
            received_us: 2_000,
        };
        assert_eq!(sample.rtt_us(), 1_000);
        assert_eq!(sample.offset_us(), 50_000);
    }

    #[test]
    fn the_shortest_round_trip_wins_and_bounds_the_error() {
        let mut estimator = ClockOffsetEstimator::default();
        assert!(estimator.estimate().is_none());
        // Slow and lopsided: 9 ms there, 1 ms back.
        estimator.add(OffsetSample {
            sent_us: 0,
            runtime_time_us: 9_000 - 20_000,
            received_us: 10_000,
        });
        // Fast and symmetric.
        estimator.add(OffsetSample {
            sent_us: 50_000,
            runtime_time_us: 50_500 - 20_000,
            received_us: 51_000,
        });
        let offset = estimator.estimate().unwrap();
        assert_eq!(offset.offset_us, -20_000);
        assert_eq!(offset.rtt_us, 1_000);
        assert_eq!(offset.uncertainty_us, 500);
        assert_eq!(offset.samples, 2);
        assert_eq!(offset.to_runtime_us(70_000), 50_000);
        assert_eq!(offset.to_robot_us(50_000), 70_000);
    }

    #[test]
    fn a_reply_before_its_request_is_ignored() {
        let mut estimator = ClockOffsetEstimator::default();
        assert!(!estimator.add(OffsetSample {
            sent_us: 10,
            runtime_time_us: 0,
            received_us: 5,
        }));
        assert!(estimator.estimate().is_none());
    }

    #[test]
    fn the_window_keeps_the_newest_round_trips() {
        let mut estimator = ClockOffsetEstimator::new(2);
        let sample = |sent_us: i64, rtt_us: i64| OffsetSample {
            sent_us,
            runtime_time_us: sent_us,
            received_us: sent_us + rtt_us,
        };
        estimator.add(sample(0, 10));
        estimator.add(sample(100, 50));
        estimator.add(sample(200, 40));
        let offset = estimator.estimate().unwrap();
        assert_eq!(offset.rtt_us, 40, "the shortest of the two newest");
        assert_eq!(offset.samples, 2);
        estimator.clear();
        assert!(estimator.estimate().is_none());
    }

    #[test]
    fn the_offset_is_stable_on_a_jittery_lopsided_network() {
        for true_offset in [-3_600_000_000_i64, -1_520, 0, 987_654_321] {
            let mut network = Network::new(true_offset, 5_000, 20_000);
            let mut estimator = ClockOffsetEstimator::default();
            let mut estimates = Vec::new();
            for _ in 0..200 {
                estimator.add(network.round_trip());
                let offset = estimator.estimate().unwrap();
                // Never further from the truth than half its round trip.
                assert!(
                    (offset.offset_us - true_offset).abs() <= offset.uncertainty_us,
                    "{offset:?} vs {true_offset}"
                );
                estimates.push(offset.offset_us);
            }
            // Once the window is full, the estimate moves within a few
            // milliseconds although single round trips vary by up to 40 ms.
            let settled = &estimates[OFFSET_WINDOW..];
            let spread = settled.iter().max().unwrap() - settled.iter().min().unwrap();
            assert!(spread <= 5_000, "spread {spread} us for {true_offset}");
            let worst = settled
                .iter()
                .map(|o| (o - true_offset).abs())
                .max()
                .unwrap();
            assert!(worst <= 5_000, "off by {worst} us for {true_offset}");
        }
    }

    #[test]
    fn single_round_trips_on_that_network_are_far_less_stable() {
        let mut network = Network::new(0, 5_000, 20_000);
        let raw: Vec<i64> = (0..200).map(|_| network.round_trip().offset_us()).collect();
        let spread = raw.iter().max().unwrap() - raw.iter().min().unwrap();
        assert!(
            spread > 10_000,
            "the network is jittery: spread {spread} us"
        );
    }
}
