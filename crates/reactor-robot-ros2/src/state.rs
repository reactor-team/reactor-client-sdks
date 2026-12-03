//! The bridge's state: messages read from ROS 2 topics, stamped from their
//! headers, and put into the state of the capture whose stamp is nearest.
//!
//! Each entry of the `state` section is a topic of a stamped message type,
//! `sensor_msgs/msg/JointState` by default, subscribed untyped, with the
//! message as JSON, as the cameras are ([`cameras`](crate::cameras)).
//!
//! * **Stamped from the header.** A message's stamp is its `header.stamp`,
//!   converted to the robot's clock as soon as it arrives
//!   ([`Clock::from_ros_time`]). A message with no header, or whose stamp
//!   converts to before the robot clock's epoch, is refused, logged and
//!   counted; so is one not newer than the newest of its topic.
//! * **Copied by field.** The fields the entry lists, top-level fields of the
//!   message, are copied as they are: for a joint state, by default, `name`,
//!   `position` and `velocity`, arrays in the joints' order. A message that
//!   lacks one of them is refused. They go at the top level of the capture's
//!   state, or under the entry's `key`.
//! * **Nearest the capture.** Each topic keeps its recent messages. A capture
//!   takes, from each topic, the message whose stamp is nearest its own, the
//!   newer of two as near, among those that have arrived by the time it is
//!   sent. Unlike a camera's frame, a message may go into more than one
//!   capture: a joint state published slower than the captures still gives
//!   each its nearest reading. A topic with no message within its
//!   `max_skew_ms` of the capture is left out of that capture's state, and
//!   counted in [`StateStats::left_out`]; a capture no topic gives anything
//!   to carries no state.
//!
//! The state carries the capture's stamp: the model joins it with the frames
//! as one observation.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

use reactor_robot::{Capture, Clock};
use serde_json::{Map, Value};

use crate::cameras::{header_stamp, DecodeError, RosTime, StampConverter};
use crate::config::{StateEntry, JOINT_STATE_FIELDS, JOINT_STATE_TYPE};

/// The recent messages each state topic keeps to pick the nearest from:
/// half a second of a joint state published at 500 Hz. An older message is
/// dropped as a new one arrives.
pub const RING_MESSAGES: usize = 256;

/// Why a state message was not kept.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StateRefused {
    /// The message has no `header.stamp` the bridge reads.
    #[error("{0} is missing or not of its type")]
    Stamp(&'static str),
    /// The message is not a JSON object, or lacks a field the entry copies.
    #[error("the message has no field {0:?}")]
    Field(String),
    /// The stamp converts to before the robot clock's epoch: the message is
    /// older than the bridge.
    #[error("header.stamp converts to {capture_time_us} us, before the robot's clock started")]
    BeforeClock {
        /// The converted stamp.
        capture_time_us: i64,
    },
    /// The stamp is not newer than the newest of the topic.
    #[error("header.stamp converts to {capture_time_us} us, not newer than {newest_us} us")]
    NotNewer {
        /// The converted stamp.
        capture_time_us: i64,
        /// The newest stamp of the topic.
        newest_us: i64,
    },
}

/// What a state topic did so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StateStats {
    /// Messages kept.
    pub received: u64,
    /// Messages without a stamp or a field the entry copies, or whose stamp
    /// converts to before the robot's clock started.
    pub refused: u64,
    /// Messages whose stamp was not newer than the newest of the topic.
    pub not_newer: u64,
    /// Captures this topic gave a message to.
    pub used: u64,
    /// Captures this topic had no message for within its `max_skew_ms`.
    pub left_out: u64,
}

/// One message kept: its stamp, and the fields copied from it.
struct Reading {
    capture_time_us: i64,
    fields: Map<String, Value>,
}

/// One state topic: what it copies, where it goes, and its recent messages,
/// oldest first.
struct Topic {
    topic: String,
    fields: Option<Vec<String>>,
    key: Option<String>,
    max_skew_us: i64,
    ring: VecDeque<Reading>,
    stats: StateStats,
    /// The last refusal logged, so a topic that keeps sending one kind of
    /// bad message logs it once.
    last_refusal: Option<String>,
    /// Whether the topic was left out of the last capture, so a topic that
    /// stays silent logs it once.
    left_out: bool,
}

impl Topic {
    fn new(entry: &StateEntry) -> Self {
        let fields = entry.fields.clone().or_else(|| {
            (entry.kind == JOINT_STATE_TYPE)
                .then(|| JOINT_STATE_FIELDS.iter().map(|f| (*f).to_owned()).collect())
        });
        Self {
            topic: entry.topic.clone(),
            fields,
            key: entry.key.clone(),
            max_skew_us: (entry.max_skew_ms * 1_000.0).round() as i64,
            ring: VecDeque::new(),
            stats: StateStats::default(),
            last_refusal: None,
            left_out: false,
        }
    }

    /// The fields copied from `message`: those listed, or every field but
    /// `header`.
    fn copy(&self, message: &Value) -> Result<Map<String, Value>, StateRefused> {
        let object = message
            .as_object()
            .ok_or_else(|| StateRefused::Field("header".into()))?;
        match &self.fields {
            Some(fields) => fields
                .iter()
                .map(|field| {
                    object
                        .get(field)
                        .map(|value| (field.clone(), value.clone()))
                        .ok_or_else(|| StateRefused::Field(field.clone()))
                })
                .collect(),
            None => Ok(object
                .iter()
                .filter(|(field, _)| *field != "header")
                .map(|(field, value)| (field.clone(), value.clone()))
                .collect()),
        }
    }

    fn push(&mut self, reading: Reading) -> Result<(), StateRefused> {
        if let Some(newest) = self
            .ring
            .back()
            .filter(|n| reading.capture_time_us <= n.capture_time_us)
        {
            self.stats.not_newer += 1;
            return Err(StateRefused::NotNewer {
                capture_time_us: reading.capture_time_us,
                newest_us: newest.capture_time_us,
            });
        }
        self.ring.push_back(reading);
        if self.ring.len() > RING_MESSAGES {
            self.ring.pop_front();
        }
        self.stats.received += 1;
        Ok(())
    }

    /// The message whose stamp is nearest `capture_time_us`, the newer of
    /// two as near, if it is within the topic's skew.
    fn nearest(&self, capture_time_us: i64) -> Option<&Reading> {
        self.ring
            .iter()
            .enumerate()
            .min_by_key(|(i, r)| {
                (
                    (r.capture_time_us - capture_time_us).unsigned_abs(),
                    usize::MAX - i,
                )
            })
            .map(|(_, r)| r)
            .filter(|r| (r.capture_time_us - capture_time_us).abs() <= self.max_skew_us)
    }
}

/// The bridge's state topics: the messages they deliver, and the state of
/// each capture built from them. Shared by the node's subscriptions, which
/// [`receive`](Self::receive) messages, and the capture loop, which
/// [`fill`](Self::fill)s each capture before it is sent.
pub struct StateHub {
    topics: Mutex<Vec<Topic>>,
    convert: StampConverter,
}

impl StateHub {
    /// The state entries listed, whose stamps convert to `clock` by their age
    /// on the wall clock ([`Clock::from_ros_time`]).
    pub fn new(entries: &[StateEntry], clock: Clock) -> Self {
        Self::with_converter(
            entries,
            Box::new(move |t: RosTime| clock.from_ros_time(t.sec, t.nanosec)),
        )
    }

    /// The state entries listed, whose stamps convert with `convert`. See
    /// [`new`](Self::new).
    pub fn with_converter(entries: &[StateEntry], convert: StampConverter) -> Self {
        Self {
            topics: Mutex::new(entries.iter().map(Topic::new).collect()),
            convert,
        }
    }

    /// Keeps the fields of `message`, which the topic of the entry at index
    /// `entry` delivered, stamped with its `header.stamp` converted to the
    /// robot's clock. Returns that stamp.
    ///
    /// A refused message is logged, once for as long as the topic keeps
    /// sending the same refusal, and counted in [`StateStats`].
    ///
    /// # Errors
    ///
    /// The [`StateRefused`] that says why the message is not kept.
    ///
    /// # Panics
    ///
    /// When `entry` is not the index of one of the entries.
    pub fn receive(&self, entry: usize, message: &Value) -> Result<i64, StateRefused> {
        // Converted before the lock is taken, so waiting on it does not age
        // the stamp.
        let stamp = header_stamp(message)
            .map(|t| (self.convert)(t))
            .map_err(|error| match error {
                DecodeError::Field(field) => StateRefused::Stamp(field),
                _ => StateRefused::Stamp("header.stamp"),
            });
        let mut topics = self.lock();
        let topic = &mut topics[entry];
        let result = stamp.and_then(|capture_time_us| {
            if capture_time_us < 0 {
                return Err(StateRefused::BeforeClock { capture_time_us });
            }
            let fields = topic.copy(message)?;
            topic.push(Reading {
                capture_time_us,
                fields,
            })?;
            Ok(capture_time_us)
        });
        match &result {
            Ok(_) => topic.last_refusal = None,
            Err(refused) => {
                if !matches!(refused, StateRefused::NotNewer { .. }) {
                    topic.stats.refused += 1;
                }
                let message = refused.to_string();
                if topic.last_refusal.as_deref() != Some(message.as_str()) {
                    log::warn!("state {:?}: message refused: {message}", topic.topic);
                    topic.last_refusal = Some(message);
                }
            }
        }
        result
    }

    /// The state of a capture stamped `capture_time_us`: from each topic,
    /// the fields of the message nearest it, at the top level or under the
    /// entry's key; `None` when no topic has a message within its skew.
    pub fn state_at(&self, capture_time_us: i64) -> Option<Value> {
        let mut state = Map::new();
        for topic in self.lock().iter_mut() {
            let Some(reading) = topic.nearest(capture_time_us) else {
                topic.stats.left_out += 1;
                if !topic.left_out {
                    log::warn!(
                        "state {:?}: no message within {} us of a capture; left out \
                         until one is",
                        topic.topic,
                        topic.max_skew_us
                    );
                    topic.left_out = true;
                }
                continue;
            };
            let fields = reading.fields.clone();
            match &topic.key {
                Some(key) => {
                    state.insert(key.clone(), Value::Object(fields));
                }
                None => state.extend(fields),
            }
            topic.stats.used += 1;
            topic.left_out = false;
        }
        (!state.is_empty()).then_some(Value::Object(state))
    }

    /// Sets the state of `capture` to [`state_at`](Self::state_at) its
    /// stamp, if there is one; the capture is otherwise left as it was.
    pub fn fill(&self, capture: &mut Capture) {
        if let Some(state) = self.state_at(capture.capture_time_us()) {
            // An object, which a capture always takes.
            if let Err(error) = capture.state(state) {
                log::warn!("state left out of the capture: {error}");
            }
        }
    }

    /// What each topic did so far, by topic, in the order listed.
    pub fn stats(&self) -> Vec<(String, StateStats)> {
        self.lock()
            .iter()
            .map(|t| (t.topic.clone(), t.stats))
            .collect()
    }

    /// The hub's lock, which no code under it can panic while holding; taken
    /// all the same if one did.
    fn lock(&self) -> MutexGuard<'_, Vec<Topic>> {
        self.topics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde_json::json;

    use super::*;
    use crate::cameras::CameraHub;
    use crate::config::{CameraEntry, ImageType, DEFAULT_MAX_SKEW_MS};

    /// The ROS time every recorded message is stamped near.
    const T0_SEC: i32 = 1_767_225_600;

    /// A `sensor_msgs/msg/JointState` as r2r delivers it from an untyped
    /// subscription, recorded to JSON: two joints, with positions,
    /// velocities and efforts.
    fn recorded() -> Value {
        serde_json::from_str(include_str!("../testdata/joint_state.json")).unwrap()
    }

    /// The recorded message with its stamp moved to `offset_us` microseconds
    /// past [`T0_SEC`], and its first position set to `position`, so a test
    /// can tell the messages apart.
    fn joint_state(offset_us: i64, position: f64) -> Value {
        let mut message = recorded();
        let ns = i64::from(T0_SEC) * 1_000_000_000 + offset_us * 1_000;
        message["header"]["stamp"] = json!({
            "sec": ns.div_euclid(1_000_000_000),
            "nanosec": ns.rem_euclid(1_000_000_000),
        });
        message["position"][0] = json!(position);
        message
    }

    /// Converts a ROS time to microseconds past [`T0_SEC`], so the stamps of
    /// a test do not depend on when it runs.
    fn since_t0() -> StampConverter {
        Box::new(|t: RosTime| {
            (i64::from(t.sec) - i64::from(T0_SEC)) * 1_000_000 + i64::from(t.nanosec) / 1_000
        })
    }

    fn entry(topic: &str) -> StateEntry {
        StateEntry {
            topic: topic.into(),
            kind: JOINT_STATE_TYPE.into(),
            fields: None,
            key: None,
            max_skew_ms: DEFAULT_MAX_SKEW_MS,
        }
    }

    fn joints() -> StateHub {
        StateHub::with_converter(&[entry("/joint_states")], since_t0())
    }

    fn first_position(state: &Value) -> f64 {
        state["position"][0].as_f64().unwrap()
    }

    #[test]
    fn a_joint_state_gives_its_names_positions_and_velocities() {
        let hub = joints();
        assert_eq!(hub.receive(0, &recorded()).unwrap(), 20_000);
        let message = recorded();
        assert_eq!(
            hub.state_at(20_000).unwrap(),
            json!({
                "name": message["name"],
                "position": message["position"],
                "velocity": message["velocity"],
            }),
            "without the header and the efforts"
        );
    }

    #[test]
    fn a_capture_takes_the_message_nearest_its_stamp() {
        let hub = joints();
        for (offset, position) in [(0, 0.0), (10_000, 1.0), (20_000, 2.0), (30_000, 3.0)] {
            hub.receive(0, &joint_state(offset, position)).unwrap();
        }
        assert_eq!(first_position(&hub.state_at(18_000).unwrap()), 2.0);
        assert_eq!(first_position(&hub.state_at(12_000).unwrap()), 1.0);
        assert_eq!(
            first_position(&hub.state_at(15_000).unwrap()),
            2.0,
            "of two as near, the newer"
        );
        assert_eq!(
            first_position(&hub.state_at(31_000).unwrap()),
            3.0,
            "a message goes into more than one capture"
        );
        assert_eq!(first_position(&hub.state_at(-2_000).unwrap()), 0.0);
        assert_eq!(hub.stats()[0].1.used, 5);
    }

    #[test]
    fn the_state_goes_into_the_capture_with_the_capture_stamp() {
        let hub = joints();
        hub.receive(0, &joint_state(10_000, 1.0)).unwrap();
        hub.receive(0, &joint_state(20_000, 2.0)).unwrap();
        let mut capture = Capture::at(19_000).unwrap();
        hub.fill(&mut capture);
        assert_eq!(capture.capture_time_us(), 19_000);
        assert_eq!(first_position(capture.captured_state().unwrap()), 2.0);
    }

    #[test]
    fn each_capture_of_the_cameras_gets_the_state_nearest_its_stamp() {
        let cameras = CameraHub::with_converter(
            &[CameraEntry {
                name: "scene".into(),
                topic: "/camera/color/image_raw".into(),
                kind: ImageType::Image,
            }],
            0,
            since_t0(),
        );
        let hub = joints();
        let image = |offset_us: i64| {
            let mut message: Value =
                serde_json::from_str(include_str!("../testdata/image_rgb8.json")).unwrap();
            message["header"]["stamp"] = joint_state(offset_us, 0.0)["header"]["stamp"].clone();
            message
        };
        // Joints at 100 Hz, a camera at 30 Hz, interleaved as they arrive.
        let mut sent = Vec::new();
        for tick in 0..10_i64 {
            hub.receive(0, &joint_state(tick * 10_000, tick as f64))
                .unwrap();
            if tick % 3 == 1 {
                // Exposed 4 ms after the joint state of this tick.
                cameras.receive(0, &image(tick * 10_000 + 4_000)).unwrap();
                let mut capture = cameras.take_capture().unwrap();
                hub.fill(&mut capture);
                sent.push(capture);
            }
        }
        let got: Vec<(i64, f64)> = sent
            .iter()
            .map(|c| {
                (
                    c.capture_time_us(),
                    first_position(c.captured_state().unwrap()),
                )
            })
            .collect();
        assert_eq!(got, [(14_000, 1.0), (44_000, 4.0), (74_000, 7.0)]);
    }

    #[test]
    fn a_message_too_far_from_the_capture_is_left_out() {
        let hub = joints();
        hub.receive(0, &joint_state(0, 1.0)).unwrap();
        assert!(hub.state_at(100_000).is_some(), "within 100 ms, inclusive");
        assert_eq!(hub.state_at(100_001), None);
        assert_eq!(hub.state_at(-100_001), None);

        let mut capture = Capture::at(500_000).unwrap();
        hub.fill(&mut capture);
        assert_eq!(capture.captured_state(), None, "no state at all");

        let stats = hub.stats()[0].1;
        assert_eq!((stats.used, stats.left_out), (1, 3));
    }

    #[test]
    fn a_topic_with_no_message_yet_is_left_out() {
        let hub = joints();
        assert_eq!(hub.state_at(0), None);
        assert_eq!(hub.stats()[0].1.left_out, 1);
    }

    #[test]
    fn topics_with_a_key_go_under_it_and_others_at_the_top() {
        let gripper = StateEntry {
            topic: "/gripper/joint_states".into(),
            kind: JOINT_STATE_TYPE.into(),
            fields: Some(vec!["position".into(), "effort".into()]),
            key: Some("gripper".into()),
            max_skew_ms: 5.0,
        };
        let hub = StateHub::with_converter(&[entry("/joint_states"), gripper], since_t0());
        hub.receive(0, &joint_state(10_000, 1.0)).unwrap();
        hub.receive(1, &joint_state(12_000, 9.0)).unwrap();

        let state = hub.state_at(10_000).unwrap();
        assert_eq!(first_position(&state), 1.0);
        assert_eq!(state["gripper"]["position"][0], 9.0);
        assert_eq!(state["gripper"]["effort"], recorded()["effort"]);
        assert_eq!(
            state.as_object().unwrap().len(),
            4,
            "name, position, velocity and gripper"
        );

        // The gripper's 5 ms is narrower than the arm's 100.
        let state = hub.state_at(20_000).unwrap();
        assert_eq!(first_position(&state), 1.0);
        assert!(state.get("gripper").is_none());
    }

    #[test]
    fn a_type_without_fields_listed_copies_every_field_but_the_header() {
        let wrench = StateEntry {
            topic: "/wrench".into(),
            kind: "geometry_msgs/msg/WrenchStamped".into(),
            fields: None,
            key: Some("wrench".into()),
            max_skew_ms: DEFAULT_MAX_SKEW_MS,
        };
        let hub = StateHub::with_converter(&[wrench], since_t0());
        let mut message = recorded();
        let header = message["header"].clone();
        message = json!({
            "header": header,
            "wrench": {"force": {"x": 1.0, "y": 0.0, "z": -2.5}},
        });
        hub.receive(0, &message).unwrap();
        assert_eq!(
            hub.state_at(20_000).unwrap(),
            json!({"wrench": {"wrench": {"force": {"x": 1.0, "y": 0.0, "z": -2.5}}}})
        );
    }

    #[test]
    fn a_message_without_a_stamp_or_a_field_is_refused_and_counted() {
        let hub = joints();
        let mut no_header = recorded();
        no_header.as_object_mut().unwrap().remove("header");
        for _ in 0..2 {
            assert_eq!(
                hub.receive(0, &no_header).unwrap_err(),
                StateRefused::Stamp("header.stamp.sec")
            );
        }
        let mut no_velocity = recorded();
        no_velocity.as_object_mut().unwrap().remove("velocity");
        assert_eq!(
            hub.receive(0, &no_velocity).unwrap_err(),
            StateRefused::Field("velocity".into())
        );
        assert_eq!(
            hub.receive(0, &json!([1, 2])).unwrap_err(),
            StateRefused::Stamp("header.stamp.sec")
        );

        hub.receive(0, &recorded()).unwrap();
        let stats = hub.stats()[0].1;
        assert_eq!((stats.refused, stats.received), (4, 1));
    }

    #[test]
    fn a_message_not_newer_than_its_topic_is_refused() {
        let hub = joints();
        hub.receive(0, &joint_state(20_000, 2.0)).unwrap();
        for offset in [20_000, 10_000] {
            assert_eq!(
                hub.receive(0, &joint_state(offset, 1.0)).unwrap_err(),
                StateRefused::NotNewer {
                    capture_time_us: offset,
                    newest_us: 20_000
                }
            );
        }
        assert_eq!(first_position(&hub.state_at(10_000).unwrap()), 2.0);
        let stats = hub.stats()[0].1;
        assert_eq!((stats.received, stats.not_newer, stats.refused), (1, 2, 0));
    }

    #[test]
    fn a_stamp_from_before_the_robot_clock_is_refused() {
        let hub = StateHub::with_converter(&[entry("/joint_states")], Box::new(|_| -5));
        assert_eq!(
            hub.receive(0, &recorded()).unwrap_err(),
            StateRefused::BeforeClock {
                capture_time_us: -5
            }
        );
        assert_eq!(hub.stats()[0].1.refused, 1);
    }

    #[test]
    fn a_topic_keeps_its_recent_messages_only() {
        let hub = joints();
        for i in 0..(RING_MESSAGES as i64 + 4) {
            hub.receive(0, &joint_state(i * 100, i as f64)).unwrap();
        }
        // The nearest kept to 0 is the oldest left in the ring.
        assert_eq!(first_position(&hub.state_at(0).unwrap()), 4.0);
    }

    #[test]
    fn a_message_is_stamped_from_its_header_converted_to_the_robot_clock() {
        let clock = Clock::new();
        let hub = StateHub::new(&[entry("/joint_states")], clock);
        // Long enough after the clock's epoch that the stamp is after it.
        thread::sleep(Duration::from_millis(30));
        // A message stamped 20 ms ago, by the wall clock ROS time follows.
        let stamped =
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap() - Duration::from_millis(20);
        let mut message = recorded();
        message["header"]["stamp"] = json!({
            "sec": stamped.as_secs(),
            "nanosec": stamped.subsec_nanos(),
        });
        let received_us = clock.now_us();
        let stamp_us = hub.receive(0, &message).unwrap();
        let age_us = received_us - stamp_us;
        assert!(
            (15_000..=60_000).contains(&age_us),
            "the message is {age_us} us old, not about 20 ms"
        );
        assert!(hub.state_at(stamp_us).is_some());
    }
}
