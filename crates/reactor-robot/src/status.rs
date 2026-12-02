//! How the session goes, as the model tells it: the `robot_status` message,
//! typed, and the one thread that hands it to a client.
//!
//! A robot policy sends `robot_status` to a client right after its `joined`,
//! to every client when the session's state changes (the connections per
//! role, the cameras refused, the robot's clock offset known or not, the
//! policy on or off), once a second while its streamed policy loop runs, and
//! as the reply to the built-in `get_robot_status` command:
//!
//! ```text
//! {"type": "robot_status", "data": {"runtime_time_us": 81234567890, "steps": 412,
//!  "connections": {"robot": 1, "operator": 2}, "refusing": [],
//!  "sync": {"pushed": 1650, "taken": 412, ...}, "buffered": {"scene": 1, "state": 2},
//!  "observe": {"accepted": 825, "refused": 0, "evicted": 793, "buffered": 32},
//!  "unstamped": 0, "actions_failed": 0, "executed_timeouts": 0,
//!  "clock_offset_us": -1520,
//!  "capture_to_action_p50_ms": 48.2, "capture_to_action_p95_ms": 61.7,
//!  "view_emitted": {"scene": 1204}, "view_stamps": {"scene": [...]},
//!  "policy_enabled": true}}
//! ```
//!
//! Counts run from the start of the session. `runtime_time_us`, the runtime's
//! clock when the status was written, is what a robot measures its clock
//! offset against ([`clock_offset`](crate::clock_offset)).
//!
//! [`StatusDelivery`] hands each parsed status to the callback set with
//! [`Robot::on_status`](crate::Robot::on_status) or
//! [`Operator::on_status`](crate::Operator::on_status), on one thread of its
//! own, in the order the messages arrived, one call at a time.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::thread;

use futures::channel::mpsc::UnboundedReceiver;
use futures::executor::block_on;
use futures::StreamExt;
use reactor_core::events::ReactorEvent;
use serde_json::{Map, Value};

use crate::actions::as_integer;

/// The message the session's status arrives as.
pub const ROBOT_STATUS: &str = "robot_status";

/// The built-in command that asks the model for a `robot_status`, answered to
/// the sender only.
pub const GET_ROBOT_STATUS: &str = "get_robot_status";

/// Why a `robot_status` message was refused.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum StatusError {
    /// The message has no `data` object.
    #[error("robot_status: data is not an object")]
    NotAnObject,
    /// A field the status needs is absent or null.
    #[error("robot_status: {0} is missing")]
    Missing(&'static str),
    /// A field holds a value of the wrong kind or out of its range.
    #[error("robot_status: {field} must be {expected}, got {got}")]
    Invalid {
        /// The field.
        field: &'static str,
        /// What the field must hold.
        expected: &'static str,
        /// The value it held.
        got: String,
    },
}

/// What the session's `observe` messages came to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObserveCounts {
    /// States accepted.
    pub accepted: u64,
    /// Messages refused as malformed.
    pub refused: u64,
    /// States dropped from a full buffer.
    pub evicted: u64,
    /// States buffered now.
    pub buffered: u64,
}

/// How a robot session's input and steps are going, as the model last told.
///
/// `runtime_time_us`, `steps` and `connections` are always there. Every other
/// field a model that predates it does not send is read as its default:
/// zero, empty, `None`, and `policy_enabled` as `true`.
#[derive(Debug, Clone, PartialEq)]
pub struct RobotStatus {
    /// The runtime's monotonic clock when the status was written, in
    /// microseconds. Not comparable with the robot's [`Clock`](crate::Clock)
    /// without the offset between them.
    pub runtime_time_us: i64,
    /// Steps the policy ran in the session.
    pub steps: u64,
    /// Connections playing each role, by role name, zero included.
    pub connections: BTreeMap<String, u64>,
    /// Cameras whose frames are refused now for carrying no stamp.
    pub refusing: Vec<String>,
    /// What the model's synchronizer did with the captures, by count name:
    /// `pushed`, `dropped`, `taken`, `skipped` and others.
    pub sync: BTreeMap<String, u64>,
    /// Items each synchronizer track holds now, by camera name and `state`.
    pub buffered: BTreeMap<String, u64>,
    /// What the session's `observe` messages came to.
    pub observe: ObserveCounts,
    /// Camera frames refused for carrying no stamp.
    pub unstamped: u64,
    /// Steps answered with `actions_failed` instead of `actions`.
    pub actions_failed: u64,
    /// Waits for the robot's `executed` report that timed out.
    pub executed_timeouts: u64,
    /// The runtime's clock minus the robot's, in microseconds, as the robot
    /// last reported it; `None` before it reports one.
    pub clock_offset_us: Option<i64>,
    /// The median milliseconds from a capture on the robot to its actions
    /// leaving the runtime, over the newest steps; `None` without a clock
    /// offset or a step.
    pub capture_to_action_p50_ms: Option<f64>,
    /// The 95th percentile of the same latency; `None` the same way.
    pub capture_to_action_p95_ms: Option<f64>,
    /// Frames emitted on each camera's view, by camera name.
    pub view_emitted: BTreeMap<String, u64>,
    /// The stamps of the newest frames emitted on each camera's view, by
    /// camera name, oldest first; `None` for a frame that had none.
    pub view_stamps: BTreeMap<String, Vec<Option<i64>>>,
    /// Whether the policy runs: `false` while an operator turned it off.
    pub policy_enabled: bool,
    /// Any field this SDK does not read, as the model sent it.
    pub extra: Map<String, Value>,
}

/// The fields [`RobotStatus`] reads; any other lands in
/// [`RobotStatus::extra`].
const KNOWN: [&str; 16] = [
    "runtime_time_us",
    "steps",
    "connections",
    "refusing",
    "sync",
    "buffered",
    "observe",
    "unstamped",
    "actions_failed",
    "executed_timeouts",
    "clock_offset_us",
    "capture_to_action_p50_ms",
    "capture_to_action_p95_ms",
    "view_emitted",
    "view_stamps",
    "policy_enabled",
];

impl RobotStatus {
    /// Parses a model message, `{"type": "robot_status", "data": {...}}`.
    ///
    /// Returns `None` for a message of another type.
    ///
    /// # Errors
    ///
    /// [`StatusError`] when `runtime_time_us`, `steps` or `connections` is
    /// missing, or any field holds a value it cannot have: a count that is not
    /// an integer of zero or more, a stamp or offset that is not an integer, a
    /// latency that is not a number, a map that is not an object.
    pub fn parse_message(message: &Value) -> Option<Result<RobotStatus, StatusError>> {
        if message.get("type").and_then(Value::as_str)? != ROBOT_STATUS {
            return None;
        }
        Some(RobotStatus::parse(
            message.get("data").unwrap_or(&Value::Null),
        ))
    }

    /// Parses the `data` of a `robot_status` message.
    ///
    /// # Errors
    ///
    /// As [`RobotStatus::parse_message`].
    pub fn parse(data: &Value) -> Result<RobotStatus, StatusError> {
        let data = data.as_object().ok_or(StatusError::NotAnObject)?;
        let f = Fields(data);
        let observe = f.counts("observe")?;
        let count = |name: &str| observe.get(name).copied().unwrap_or(0);
        Ok(RobotStatus {
            runtime_time_us: f
                .integer("runtime_time_us")?
                .ok_or(StatusError::Missing("runtime_time_us"))?,
            steps: f.unsigned("steps")?.ok_or(StatusError::Missing("steps"))?,
            connections: f
                .optional("connections")
                .ok_or(StatusError::Missing("connections"))
                .and_then(|_| f.counts("connections"))?,
            refusing: f.strings("refusing")?,
            sync: f.counts("sync")?,
            buffered: f.counts("buffered")?,
            observe: ObserveCounts {
                accepted: count("accepted"),
                refused: count("refused"),
                evicted: count("evicted"),
                buffered: count("buffered"),
            },
            unstamped: f.unsigned("unstamped")?.unwrap_or(0),
            actions_failed: f.unsigned("actions_failed")?.unwrap_or(0),
            executed_timeouts: f.unsigned("executed_timeouts")?.unwrap_or(0),
            clock_offset_us: f.integer("clock_offset_us")?,
            capture_to_action_p50_ms: f.number("capture_to_action_p50_ms")?,
            capture_to_action_p95_ms: f.number("capture_to_action_p95_ms")?,
            view_emitted: f.counts("view_emitted")?,
            view_stamps: f.view_stamps("view_stamps")?,
            policy_enabled: f.boolean("policy_enabled")?.unwrap_or(true),
            extra: data
                .iter()
                .filter(|(k, _)| !KNOWN.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        })
    }
}

/// The fields of a status's `data`; each reader gives `None` for a field
/// absent or null.
struct Fields<'a>(&'a Map<String, Value>);

impl<'a> Fields<'a> {
    fn optional(&self, field: &str) -> Option<&'a Value> {
        self.0.get(field).filter(|v| !v.is_null())
    }

    fn invalid(field: &'static str, expected: &'static str, got: &Value) -> StatusError {
        StatusError::Invalid {
            field,
            expected,
            got: got.to_string(),
        }
    }

    fn integer(&self, field: &'static str) -> Result<Option<i64>, StatusError> {
        self.optional(field)
            .map(|v| as_integer(v).ok_or_else(|| Self::invalid(field, "an integer", v)))
            .transpose()
    }

    fn unsigned(&self, field: &'static str) -> Result<Option<u64>, StatusError> {
        self.optional(field)
            .map(|v| {
                as_unsigned(v).ok_or_else(|| Self::invalid(field, "an integer of zero or more", v))
            })
            .transpose()
    }

    fn number(&self, field: &'static str) -> Result<Option<f64>, StatusError> {
        self.optional(field)
            .map(|v| {
                v.as_f64()
                    .ok_or_else(|| Self::invalid(field, "a number", v))
            })
            .transpose()
    }

    fn boolean(&self, field: &'static str) -> Result<Option<bool>, StatusError> {
        self.optional(field)
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| Self::invalid(field, "a boolean", v))
            })
            .transpose()
    }

    fn strings(&self, field: &'static str) -> Result<Vec<String>, StatusError> {
        let Some(value) = self.optional(field) else {
            return Ok(Vec::new());
        };
        value
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .map(|s| s.as_str().map(str::to_string))
                    .collect()
            })
            .ok_or_else(|| Self::invalid(field, "a list of strings", value))
    }

    /// An object of counts by name; empty when absent.
    fn counts(&self, field: &'static str) -> Result<BTreeMap<String, u64>, StatusError> {
        let expected = "an object of integers of zero or more";
        let Some(value) = self.optional(field) else {
            return Ok(BTreeMap::new());
        };
        let object = value
            .as_object()
            .ok_or_else(|| Self::invalid(field, expected, value))?;
        object
            .iter()
            .map(|(k, v)| as_unsigned(v).map(|n| (k.clone(), n)))
            .collect::<Option<_>>()
            .ok_or_else(|| Self::invalid(field, expected, value))
    }

    fn view_stamps(
        &self,
        field: &'static str,
    ) -> Result<BTreeMap<String, Vec<Option<i64>>>, StatusError> {
        let expected = "an object of lists of integers or nulls";
        let Some(value) = self.optional(field) else {
            return Ok(BTreeMap::new());
        };
        let object = value
            .as_object()
            .ok_or_else(|| Self::invalid(field, expected, value))?;
        object
            .iter()
            .map(|(camera, stamps)| {
                let stamps = stamps.as_array()?.iter().map(|s| {
                    if s.is_null() {
                        Some(None)
                    } else {
                        as_integer(s).map(Some)
                    }
                });
                Some((camera.clone(), stamps.collect::<Option<Vec<_>>>()?))
            })
            .collect::<Option<_>>()
            .ok_or_else(|| Self::invalid(field, expected, value))
    }
}

fn as_unsigned(value: &Value) -> Option<u64> {
    as_integer(value).and_then(|n| u64::try_from(n).ok())
}

/// The callback statuses are handed to.
pub type StatusCallback = Arc<dyn Fn(RobotStatus) + Send + Sync + 'static>;

/// Hands the `robot_status` messages of a session to a client's callback, on
/// one thread.
///
/// The thread reads the core client's events in order, parses each
/// `robot_status` and calls the callback with it, so calls follow the order
/// the messages arrived and never overlap. The reply to a `get_robot_status`
/// the client sent arrives as one too. A malformed status is logged and not
/// handed on. The thread ends when the core client is dropped.
pub struct StatusDelivery {
    callback: Arc<Mutex<Option<StatusCallback>>>,
}

impl StatusDelivery {
    /// Starts the thread on `events`, a subscription to the core client.
    ///
    /// # Panics
    ///
    /// When the operating system cannot start a thread, as
    /// [`std::thread::spawn`] does.
    pub fn start(events: UnboundedReceiver<ReactorEvent>) -> StatusDelivery {
        let callback = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&callback);
        thread::Builder::new()
            .name("reactor-robot-status".into())
            .spawn(move || deliver(events, &slot))
            .expect("failed to start the robot status thread");
        StatusDelivery { callback }
    }

    /// Sets the callback, replacing the one set before. Statuses that arrive
    /// while none is set are dropped.
    pub fn set(&self, callback: StatusCallback) {
        *self.callback.lock().unwrap() = Some(callback);
    }
}

/// The status thread: one event at a time, until the core client is gone.
fn deliver(mut events: UnboundedReceiver<ReactorEvent>, callback: &Mutex<Option<StatusCallback>>) {
    while let Some(event) = block_on(events.next()) {
        let ReactorEvent::Message(message) = event else {
            continue;
        };
        match RobotStatus::parse_message(&message) {
            None => {}
            Some(Ok(status)) => {
                // Taken out of the lock, so the callback may set another.
                let current = callback.lock().unwrap().clone();
                if let Some(current) = current {
                    current(status);
                }
            }
            Some(Err(error)) => log::warn!("refused a status from the model: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn full() -> Value {
        json!({
            "runtime_time_us": 81_234_567_890_i64,
            "steps": 412,
            "connections": {"robot": 1, "operator": 2},
            "refusing": ["wrist"],
            "sync": {"pushed": 1650, "dropped": 0, "taken": 412.0, "skipped": 3},
            "buffered": {"scene": 1, "state": 2},
            "observe": {"accepted": 825, "refused": 1, "evicted": 793, "buffered": 32},
            "unstamped": 4,
            "actions_failed": 5,
            "executed_timeouts": 6,
            "clock_offset_us": -1520,
            "capture_to_action_p50_ms": 48.2,
            "capture_to_action_p95_ms": 61.7,
            "view_emitted": {"scene": 1204},
            "view_stamps": {"scene": [null, 1_712_345_678_900_i64, 1_712_345_678_901.0]},
            "policy_enabled": false,
            "episode": {"id": "ep_1"},
        })
    }

    #[test]
    fn reads_every_field_with_integers_sent_as_numbers() {
        let status = RobotStatus::parse(&full()).unwrap();
        assert_eq!(status.runtime_time_us, 81_234_567_890);
        assert_eq!(status.steps, 412);
        assert_eq!(status.connections["robot"], 1);
        assert_eq!(status.connections["operator"], 2);
        assert_eq!(status.refusing, ["wrist"]);
        assert_eq!(status.sync["taken"], 412);
        assert_eq!(status.buffered["state"], 2);
        assert_eq!(
            status.observe,
            ObserveCounts {
                accepted: 825,
                refused: 1,
                evicted: 793,
                buffered: 32
            }
        );
        assert_eq!(
            (
                status.unstamped,
                status.actions_failed,
                status.executed_timeouts
            ),
            (4, 5, 6)
        );
        assert_eq!(status.clock_offset_us, Some(-1520));
        assert_eq!(status.capture_to_action_p50_ms, Some(48.2));
        assert_eq!(status.capture_to_action_p95_ms, Some(61.7));
        assert_eq!(status.view_emitted["scene"], 1204);
        assert_eq!(
            status.view_stamps["scene"],
            [None, Some(1_712_345_678_900), Some(1_712_345_678_901)]
        );
        assert!(!status.policy_enabled);
        assert_eq!(status.extra.len(), 1);
        assert_eq!(status.extra["episode"], json!({"id": "ep_1"}));
    }

    #[test]
    fn fields_a_model_does_not_send_are_read_as_their_default() {
        let status = RobotStatus::parse(&json!({
            "runtime_time_us": 7,
            "steps": 0,
            "connections": {"robot": 0},
            "clock_offset_us": null,
            "capture_to_action_p50_ms": null,
        }))
        .unwrap();
        assert!(status.refusing.is_empty());
        assert!(status.sync.is_empty());
        assert_eq!(status.observe, ObserveCounts::default());
        assert_eq!(status.clock_offset_us, None);
        assert_eq!(status.capture_to_action_p50_ms, None);
        assert_eq!(status.capture_to_action_p95_ms, None);
        assert!(status.view_stamps.is_empty());
        assert!(status.policy_enabled);
        assert!(status.extra.is_empty());
    }

    #[test]
    fn a_status_without_its_stamp_steps_or_connections_is_refused() {
        for field in ["runtime_time_us", "steps", "connections"] {
            let mut data = full();
            data.as_object_mut().unwrap().remove(field);
            assert_eq!(
                RobotStatus::parse(&data),
                Err(StatusError::Missing(field)),
                "{field}"
            );
        }
        assert_eq!(
            RobotStatus::parse(&json!([1])),
            Err(StatusError::NotAnObject)
        );
    }

    #[test]
    fn a_field_of_the_wrong_kind_is_refused_and_named() {
        let cases = [
            ("runtime_time_us", json!(1.5)),
            ("steps", json!(-1)),
            ("connections", json!({"robot": "one"})),
            ("refusing", json!("wrist")),
            ("sync", json!([1])),
            ("observe", json!({"accepted": -2})),
            ("clock_offset_us", json!("-1520")),
            ("capture_to_action_p50_ms", json!("fast")),
            ("view_stamps", json!({"scene": [1.5]})),
            ("policy_enabled", json!(1)),
        ];
        for (field, value) in cases {
            let mut data = full();
            data[field] = value;
            match RobotStatus::parse(&data) {
                Err(StatusError::Invalid { field: named, .. }) => assert_eq!(named, field),
                other => panic!("{field}: expected Invalid, got {other:?}"),
            }
        }
    }

    #[test]
    fn only_a_robot_status_message_is_read() {
        let message = json!({"type": "robot_status", "data": full()});
        assert!(matches!(
            RobotStatus::parse_message(&message),
            Some(Ok(RobotStatus { steps: 412, .. }))
        ));
        assert!(RobotStatus::parse_message(&json!({"type": "actions", "data": {}})).is_none());
        assert!(RobotStatus::parse_message(&json!({"data": full()})).is_none());
        assert_eq!(
            RobotStatus::parse_message(&json!({"type": "robot_status"})),
            Some(Err(StatusError::NotAnObject))
        );
    }
}
