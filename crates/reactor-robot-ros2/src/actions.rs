//! The bridge's actions: each chunk the policy sends, published on the topic
//! of the `actions` section, as a joint trajectory or as JSON.
//!
//! * **A joint trajectory.** Each chunk becomes one
//!   `trajectory_msgs/msg/JointTrajectory` of positions, for a ros2_control
//!   joint trajectory controller. Its joints are the columns the section's
//!   `joints` lists, by the names the policy gives its columns, or, with no
//!   `joints`, every column under the policy's names. Row `i` of the chunk is
//!   due at the capture's stamp plus `i * dt_ms`, on the robot's clock, as
//!   the SDK plays it ([`due_us`]); the trajectory starts when it is
//!   published (a zero `header.stamp`), and each point's `time_from_start`
//!   is how long after that its row is due. A row already due when the chunk
//!   is published is left out and counted as late, as the SDK skips a late
//!   row; a chunk whose every row is late publishes nothing. The points left
//!   have `time_from_start` above zero and strictly increasing, and as many
//!   positions as joints, which is what the controller accepts.
//! * **JSON.** Each chunk is published as `{"type": "actions", "data":
//!   {...}}` in a `std_msgs/msg/String`, with every field the policy sent,
//!   and each hold as `{"type": "hold", "data": {...}}`, for a node of the
//!   host's own to play.
//!
//! When the robot holds, a joint trajectory does what `on_hold` says: by
//! default nothing, so the controller plays out the trajectory it has and
//! keeps its last point, or, with `stop`, an empty trajectory, which the
//! controller takes as stopping where the joints are now.

use std::sync::{Mutex, MutexGuard};

use reactor_robot::execute::due_us;
use reactor_robot::{Actions, Hold};
use serde_json::{json, Value};

use crate::config::{ActionsFormat, ActionsSection, OnHold};

/// Publishes one message, as JSON of the section's ROS 2 type, on the
/// section's topic.
pub type Publish = Box<dyn Fn(Value) -> Result<(), String> + Send + Sync>;

/// Why a chunk was not published as a joint trajectory.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActionsRefused {
    /// The policy names no column, and the section lists no joints.
    #[error("the policy names none of the {columns} columns; list them in actions.joints")]
    NoNames {
        /// The chunk's columns.
        columns: usize,
    },
    /// The policy names no column, and the section lists a number of joints
    /// other than the chunk's columns.
    #[error("actions.joints lists {joints} joints for the {columns} unnamed columns")]
    JointCount {
        /// The joints listed.
        joints: usize,
        /// The chunk's columns.
        columns: usize,
    },
    /// A joint the section lists is not a column the policy names.
    #[error("the policy names no column {0:?}")]
    MissingJoint(String),
    /// Every row of the chunk was due before it could be published.
    #[error("all {rows} rows were due before the chunk could be published")]
    Late {
        /// The chunk's rows.
        rows: usize,
    },
}

/// What the actions did so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActionsStats {
    /// Chunks published.
    pub published: u64,
    /// Chunks not published: refused, or every row late.
    pub refused: u64,
    /// Rows left out of a trajectory because they were due already.
    pub late_rows: u64,
    /// Holds published: as JSON, or as an empty trajectory.
    pub holds: u64,
    /// Messages the topic did not take.
    pub publish_errors: u64,
}

/// A chunk as a joint trajectory.
#[derive(Debug, Clone, PartialEq)]
pub struct Trajectory {
    /// The `trajectory_msgs/msg/JointTrajectory`, as JSON.
    pub message: Value,
    /// The rows left out because they were due already.
    pub late_rows: usize,
}

/// The joints a trajectory of `actions` moves, and the column of each.
///
/// # Errors
///
/// [`ActionsRefused`] when the columns cannot be named.
pub fn joint_columns(
    actions: &Actions,
    joints: Option<&[String]>,
) -> Result<(Vec<String>, Vec<usize>), ActionsRefused> {
    let columns = actions.chunk.columns();
    match (joints, &actions.names) {
        (Some(joints), Some(names)) => {
            let indices = joints
                .iter()
                .map(|joint| {
                    names
                        .iter()
                        .position(|name| name == joint)
                        .ok_or_else(|| ActionsRefused::MissingJoint(joint.clone()))
                })
                .collect::<Result<_, _>>()?;
            Ok((joints.to_vec(), indices))
        }
        (Some(joints), None) if joints.len() == columns => {
            Ok((joints.to_vec(), (0..columns).collect()))
        }
        (Some(joints), None) => Err(ActionsRefused::JointCount {
            joints: joints.len(),
            columns,
        }),
        (None, Some(names)) => Ok((names.clone(), (0..columns).collect())),
        (None, None) => Err(ActionsRefused::NoNames { columns }),
    }
}

/// `actions` as a joint trajectory of positions published at `now_us` on
/// the robot's clock, of the `joints` listed (every named column when
/// `None`). See the [module](self).
///
/// # Errors
///
/// [`ActionsRefused`] when the columns cannot be named, or every row is
/// late.
pub fn joint_trajectory(
    actions: &Actions,
    joints: Option<&[String]>,
    now_us: i64,
) -> Result<Trajectory, ActionsRefused> {
    let (names, indices) = joint_columns(actions, joints)?;
    let mut points = Vec::new();
    let mut late_rows = 0;
    let mut last_us = 0;
    for (i, row) in actions.chunk.iter().enumerate() {
        let from_start_us = due_us(actions, i).saturating_sub(now_us);
        // A row due now or before, or no later than the one before it, has
        // no time of its own on the trajectory.
        if from_start_us <= last_us {
            late_rows += 1;
            continue;
        }
        last_us = from_start_us;
        let positions: Vec<f64> = indices.iter().map(|&c| row[c]).collect();
        points.push(json!({
            "positions": positions,
            "velocities": [],
            "accelerations": [],
            "effort": [],
            "time_from_start": duration(from_start_us),
        }));
    }
    if points.is_empty() {
        return Err(ActionsRefused::Late {
            rows: actions.chunk.rows(),
        });
    }
    Ok(Trajectory {
        message: trajectory_message(names, points),
        late_rows,
    })
}

/// The empty joint trajectory, which a joint trajectory controller takes as
/// stopping where the joints are now.
pub fn stop_trajectory() -> Value {
    trajectory_message(Vec::new(), Vec::new())
}

/// `actions` as JSON: `{"type": "actions", "data": {...}}`, with the chunk
/// as an array of rows.
pub fn actions_json(actions: &Actions) -> Value {
    let chunk: Vec<&[f64]> = actions.chunk.iter().collect();
    json!({
        "type": "actions",
        "data": {
            "step": actions.step,
            "capture_time_us": actions.capture_time_us,
            "episode_id": actions.episode_id,
            "chunk": chunk,
            "dt_ms": actions.dt_ms,
            "names": actions.names,
            "extra": Value::Object(actions.extra.clone()),
            "generate_ms": actions.generate_ms,
            "observation_age_ms": actions.observation_age_ms,
        },
    })
}

/// `hold` as JSON: `{"type": "hold", "data": {reason, since_us, last_step,
/// detail}}`.
pub fn hold_json(hold: &Hold) -> Value {
    json!({
        "type": "hold",
        "data": {
            "reason": hold.reason.as_str(),
            "since_us": hold.since_us,
            "last_step": hold.last_step,
            "detail": hold.detail,
        },
    })
}

/// A `std_msgs/msg/String` holding `value` as JSON text.
pub fn string_message(value: &Value) -> Value {
    json!({ "data": value.to_string() })
}

/// A `builtin_interfaces/msg/Duration` of `us` microseconds, at least zero.
fn duration(us: i64) -> Value {
    let us = us.max(0);
    let sec = i32::try_from(us / 1_000_000).unwrap_or(i32::MAX);
    let nanosec = (us % 1_000_000) as u32 * 1_000;
    json!({ "sec": sec, "nanosec": nanosec })
}

fn trajectory_message(joint_names: Vec<String>, points: Vec<Value>) -> Value {
    json!({
        // A zero stamp: the controller starts the trajectory when it takes it.
        "header": { "stamp": { "sec": 0, "nanosec": 0 }, "frame_id": "" },
        "joint_names": joint_names,
        "points": points,
    })
}

/// Publishes the policy's chunks, and the robot's holds, as the `actions`
/// section says. Called from the SDK's threads: [`chunk`](Self::chunk) from
/// the one that hands on actions, [`hold`](Self::hold) from the one that
/// hands on holds.
pub struct ActionsBridge {
    section: ActionsSection,
    publish: Publish,
    state: Mutex<BridgeState>,
}

#[derive(Default)]
struct BridgeState {
    stats: ActionsStats,
    /// The last refusal logged, so a policy that keeps sending one kind of
    /// chunk the bridge cannot publish logs it once.
    last_refusal: Option<String>,
}

impl ActionsBridge {
    /// Publishes as `section` says, through `publish`.
    pub fn new(section: ActionsSection, publish: Publish) -> Self {
        Self {
            section,
            publish,
            state: Mutex::new(BridgeState::default()),
        }
    }

    /// Publishes `actions`, which arrived at `now_us` on the robot's clock.
    /// A chunk that cannot be published is logged, once for as long as the
    /// policy keeps sending the same kind, and counted.
    ///
    /// # Errors
    ///
    /// The [`ActionsRefused`] that says why a chunk was not published as a
    /// joint trajectory; one the topic did not take is logged and counted.
    pub fn chunk(&self, actions: &Actions, now_us: i64) -> Result<(), ActionsRefused> {
        let message = match self.section.publish {
            ActionsFormat::Json => Ok((string_message(&actions_json(actions)), 0)),
            ActionsFormat::JointTrajectory => {
                joint_trajectory(actions, self.section.joints.as_deref(), now_us)
                    .map(|t| (t.message, t.late_rows))
            }
        };
        let mut state = self.lock();
        let (message, late_rows) = match message {
            Ok(message) => message,
            Err(refused) => {
                state.stats.refused += 1;
                if let ActionsRefused::Late { rows } = refused {
                    state.stats.late_rows += rows as u64;
                }
                let text = refused.to_string();
                if state.last_refusal.as_deref() != Some(text.as_str()) {
                    log::warn!("step {}: actions not published: {text}", actions.step);
                    state.last_refusal = Some(text);
                }
                return Err(refused);
            }
        };
        state.last_refusal = None;
        state.stats.late_rows += late_rows as u64;
        drop(state);
        let published = self.send(message);
        let mut state = self.lock();
        if published {
            state.stats.published += 1;
        }
        Ok(())
    }

    /// Publishes `hold`: as JSON, or, for a joint trajectory, as `on_hold`
    /// says. Returns whether a message was published.
    pub fn hold(&self, hold: &Hold) -> bool {
        let message = match (
            self.section.publish,
            self.section.on_hold.unwrap_or_default(),
        ) {
            (ActionsFormat::Json, _) => string_message(&hold_json(hold)),
            (ActionsFormat::JointTrajectory, OnHold::Stop) => stop_trajectory(),
            (ActionsFormat::JointTrajectory, OnHold::Hold) => return false,
        };
        let published = self.send(message);
        if published {
            self.lock().stats.holds += 1;
        }
        published
    }

    /// What the actions did so far.
    pub fn stats(&self) -> ActionsStats {
        self.lock().stats
    }

    /// Publishes `message`; logs and counts a failure.
    fn send(&self, message: Value) -> bool {
        match (self.publish)(message) {
            Ok(()) => true,
            Err(error) => {
                self.lock().stats.publish_errors += 1;
                log::warn!("{}: could not publish: {error}", self.section.topic);
                false
            }
        }
    }

    /// The bridge's lock, which no code under it can panic while holding;
    /// taken all the same if one did.
    fn lock(&self) -> MutexGuard<'_, BridgeState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use reactor_robot::HoldReason;

    use super::*;

    /// A chunk of three rows of three columns, stamped at 1 s, 20 ms apart.
    fn chunk(names: Option<&[&str]>) -> Actions {
        let data = json!({
            "step": 7,
            "capture_time_us": 1_000_000,
            "episode_id": 2,
            "chunk": [[0.1, 0.2, 1.0], [0.3, 0.4, 1.0], [0.5, 0.6, 0.0]],
            "dt_ms": 20,
            "names": names,
            "generate_ms": 12.5,
            "observation_age_ms": 30.0,
            "extra": {"seed": 4},
        });
        Actions::parse(&data).unwrap()
    }

    const ARM: [&str; 3] = ["shoulder", "elbow", "gripper"];

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    /// Microseconds of a `builtin_interfaces/msg/Duration`.
    fn us_of(duration: &Value) -> i64 {
        duration["sec"].as_i64().unwrap() * 1_000_000
            + duration["nanosec"].as_i64().unwrap() / 1_000
    }

    /// Checks what a ros2_control joint trajectory controller checks of a
    /// trajectory it is sent: unique joint names, as many positions as
    /// joints in every point, and each point's time after the one before.
    fn assert_valid_for_ros2_control(message: &Value) {
        let names: Vec<&str> = message["joint_names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap())
            .collect();
        assert!(!names.is_empty());
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "joint names repeat");
        let mut last_us = 0;
        for point in message["points"].as_array().unwrap() {
            assert_eq!(point["positions"].as_array().unwrap().len(), names.len());
            for field in ["velocities", "accelerations", "effort"] {
                assert!(point[field].as_array().unwrap().is_empty(), "{field}");
            }
            let nanosec = point["time_from_start"]["nanosec"].as_u64().unwrap();
            assert!(nanosec < 1_000_000_000);
            let at = us_of(&point["time_from_start"]);
            assert!(at > last_us, "time_from_start {at} not after {last_us}");
            last_us = at;
        }
        assert_eq!(message["header"]["stamp"], json!({"sec": 0, "nanosec": 0}));
    }

    fn positions(message: &Value) -> Vec<Vec<f64>> {
        message["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                p["positions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_f64().unwrap())
                    .collect()
            })
            .collect()
    }

    fn times_us(message: &Value) -> Vec<i64> {
        message["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| us_of(&p["time_from_start"]))
            .collect()
    }

    #[test]
    fn a_chunk_becomes_a_trajectory_of_its_named_columns() {
        // Published 5 ms before the first row is due.
        let trajectory = joint_trajectory(&chunk(Some(&ARM)), None, 995_000).unwrap();
        let message = &trajectory.message;
        assert_valid_for_ros2_control(message);
        assert_eq!(message["joint_names"], json!(ARM));
        assert_eq!(
            positions(message),
            [[0.1, 0.2, 1.0], [0.3, 0.4, 1.0], [0.5, 0.6, 0.0]]
        );
        assert_eq!(times_us(message), [5_000, 25_000, 45_000], "dt_ms apart");
        assert_eq!(trajectory.late_rows, 0);
    }

    #[test]
    fn the_joints_listed_pick_their_columns_by_name() {
        let joints = strings(&["elbow", "shoulder"]);
        let trajectory = joint_trajectory(&chunk(Some(&ARM)), Some(&joints), 0).unwrap();
        assert_valid_for_ros2_control(&trajectory.message);
        assert_eq!(
            trajectory.message["joint_names"],
            json!(["elbow", "shoulder"])
        );
        assert_eq!(
            positions(&trajectory.message),
            [[0.2, 0.1], [0.4, 0.3], [0.6, 0.5]],
            "the gripper left out, in the order listed"
        );
        assert_eq!(
            times_us(&trajectory.message),
            [1_000_000, 1_020_000, 1_040_000]
        );

        let missing = strings(&["elbow", "wrist"]);
        assert_eq!(
            joint_trajectory(&chunk(Some(&ARM)), Some(&missing), 0).unwrap_err(),
            ActionsRefused::MissingJoint("wrist".into())
        );
    }

    #[test]
    fn unnamed_columns_take_the_joints_listed_in_order() {
        let joints = strings(&["a", "b", "c"]);
        let trajectory = joint_trajectory(&chunk(None), Some(&joints), 0).unwrap();
        assert_valid_for_ros2_control(&trajectory.message);
        assert_eq!(trajectory.message["joint_names"], json!(["a", "b", "c"]));
        assert_eq!(positions(&trajectory.message)[0], [0.1, 0.2, 1.0]);

        assert_eq!(
            joint_trajectory(&chunk(None), Some(&joints[..2]), 0).unwrap_err(),
            ActionsRefused::JointCount {
                joints: 2,
                columns: 3
            }
        );
        assert_eq!(
            joint_trajectory(&chunk(None), None, 0).unwrap_err(),
            ActionsRefused::NoNames { columns: 3 }
        );
    }

    #[test]
    fn rows_already_due_are_left_out() {
        // 25 ms after the capture: rows 0 (0 ms) and 1 (20 ms) are due.
        let trajectory = joint_trajectory(&chunk(Some(&ARM)), None, 1_025_000).unwrap();
        assert_valid_for_ros2_control(&trajectory.message);
        assert_eq!(trajectory.late_rows, 2);
        assert_eq!(positions(&trajectory.message), [[0.5, 0.6, 0.0]]);
        assert_eq!(times_us(&trajectory.message), [15_000]);

        // Exactly when row 0 is due: it has no time left, and is late.
        let trajectory = joint_trajectory(&chunk(Some(&ARM)), None, 1_000_000).unwrap();
        assert_eq!(trajectory.late_rows, 1);
        assert_eq!(times_us(&trajectory.message), [20_000, 40_000]);

        assert_eq!(
            joint_trajectory(&chunk(Some(&ARM)), None, 1_040_000).unwrap_err(),
            ActionsRefused::Late { rows: 3 }
        );
    }

    #[test]
    fn time_from_start_carries_whole_seconds() {
        let trajectory = joint_trajectory(&chunk(Some(&ARM)), None, 0).unwrap();
        let point = &trajectory.message["points"][2];
        assert_eq!(
            point["time_from_start"],
            json!({"sec": 1, "nanosec": 40_000_000})
        );
    }

    #[test]
    fn the_stop_trajectory_has_no_joints_and_no_points() {
        let stop = stop_trajectory();
        assert_eq!(stop["joint_names"], json!([]));
        assert_eq!(stop["points"], json!([]));
    }

    #[test]
    fn a_chunk_as_json_keeps_every_field_the_policy_sent() {
        let value = actions_json(&chunk(Some(&ARM)));
        assert_eq!(value["type"], "actions");
        let data = &value["data"];
        assert_eq!(data["step"], 7);
        assert_eq!(data["capture_time_us"], 1_000_000);
        assert_eq!(data["episode_id"], 2);
        assert_eq!(data["chunk"][2], json!([0.5, 0.6, 0.0]));
        assert_eq!(data["dt_ms"], 20.0);
        assert_eq!(data["names"], json!(ARM));
        assert_eq!(data["extra"], json!({"seed": 4}));
        assert_eq!(data["generate_ms"], 12.5);
        assert_eq!(data["observation_age_ms"], 30.0);

        let message = string_message(&value);
        let text = message["data"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), value);
    }

    fn hold(reason: HoldReason) -> Hold {
        Hold {
            reason,
            since_us: 2_000_000,
            last_step: Some(7),
            detail: None,
        }
    }

    type Sent = Arc<Mutex<Vec<Value>>>;

    fn bridge(section: &str) -> (ActionsBridge, Sent) {
        let section: ActionsSection = serde_yaml::from_str(section).unwrap();
        let sent: Sent = Arc::default();
        let sink = Arc::clone(&sent);
        let publish: Publish = Box::new(move |message| {
            sink.lock().unwrap().push(message);
            Ok(())
        });
        (ActionsBridge::new(section, publish), sent)
    }

    #[test]
    fn a_trajectory_bridge_publishes_each_chunk_and_counts_late_rows() {
        let (bridge, sent) = bridge("topic: /arm/joint_trajectory\n");
        bridge.chunk(&chunk(Some(&ARM)), 1_010_000).unwrap();
        assert_eq!(
            bridge.chunk(&chunk(None), 0).unwrap_err(),
            ActionsRefused::NoNames { columns: 3 }
        );
        bridge.chunk(&chunk(Some(&ARM)), 1_050_000).unwrap_err();
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_valid_for_ros2_control(&sent[0]);
        assert_eq!(
            bridge.stats(),
            ActionsStats {
                published: 1,
                refused: 2,
                late_rows: 4,
                holds: 0,
                publish_errors: 0,
            }
        );
    }

    #[test]
    fn a_trajectory_holds_by_publishing_nothing_or_stops_with_an_empty_one() {
        let (held, sent) = bridge("topic: /t\n");
        assert!(!held.hold(&hold(HoldReason::NoActions)));
        assert!(sent.lock().unwrap().is_empty());

        let (stopped, sent) = bridge("topic: /t\non_hold: stop\n");
        assert!(stopped.hold(&hold(HoldReason::Disconnected)));
        assert_eq!(*sent.lock().unwrap(), [stop_trajectory()]);
        assert_eq!(stopped.stats().holds, 1);
    }

    #[test]
    fn a_json_bridge_publishes_chunks_and_holds_as_strings() {
        let (bridge, sent) = bridge("publish: json\ntopic: /reactor/actions\n");
        // Unnamed columns and late rows are the host's to handle.
        bridge.chunk(&chunk(None), 5_000_000).unwrap();
        assert!(bridge.hold(&hold(HoldReason::ActionsFailed)));
        let sent = sent.lock().unwrap();
        let read = |m: &Value| serde_json::from_str::<Value>(m["data"].as_str().unwrap()).unwrap();
        assert_eq!(read(&sent[0]), actions_json(&chunk(None)));
        assert_eq!(
            read(&sent[1]),
            json!({"type": "hold", "data": {
                "reason": "actions_failed", "since_us": 2_000_000, "last_step": 7, "detail": null,
            }})
        );
        let stats = bridge.stats();
        assert_eq!((stats.published, stats.holds, stats.late_rows), (1, 1, 0));
    }

    #[test]
    fn a_message_the_topic_refuses_is_counted() {
        let section: ActionsSection = serde_yaml::from_str("topic: /t\non_hold: stop\n").unwrap();
        let bridge = ActionsBridge::new(section, Box::new(|_| Err("no publisher".into())));
        bridge.chunk(&chunk(Some(&ARM)), 0).unwrap();
        assert!(!bridge.hold(&hold(HoldReason::NoActions)));
        let stats = bridge.stats();
        assert_eq!(
            (stats.published, stats.holds, stats.publish_errors),
            (0, 0, 2)
        );
    }
}
