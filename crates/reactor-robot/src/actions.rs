//! Actions back from the policy: the `actions` message, typed, and the one
//! thread that hands them to the robot.
//!
//! After each step the model sends every client of the session an `actions`
//! message: the chunk of actions it computed, the step, and the stamp of the
//! capture the step observed, so the robot knows which of its captures the
//! chunk answers. A step whose policy failed sends `actions_failed` instead,
//! with the same step and stamp and the reason.
//!
//! The data channel carries numbers as JSON numbers with no integer type, so
//! the step and the stamp may arrive as `7.0`: a number with no fractional
//! part is read as the integer it is, and anything else is refused.
//!
//! [`ActionsDelivery`] hands the parsed actions to the callback set with
//! [`Robot::on_actions`](crate::Robot::on_actions) on one thread of its own, in
//! the order the messages arrived, one call at a time. It reads the episode
//! boundaries on that same thread, in the same order, and drops a chunk of
//! an episode other than the one running ([`episode`](crate::episode)). It
//! tells the robot's holds, in that order too, of every chunk handed on and
//! of every reason to hold that arrives with the session's events
//! ([`hold`](crate::hold)).
//!
//! In a stepped session the robot reads its actions in each step's result
//! instead ([`PolicyMessage::from_step`]): the result's data holds the same
//! fields as the `actions` message every other connection, an operator's
//! among them, receives for that step, so both give the same [`Actions`], and
//! the same a streamed step gives. [`StepActions`] hands each result to the
//! same thread, which delivers it as it does an `actions` message. A step
//! that ends without actions, with none in its result, with actions refused,
//! or with its request failed, ends the wait of its capture there too
//! ([`PendingError`](crate::pending::PendingError)).

use reactor_core::step::StepOutput;
use serde_json::{Map, Value};

/// The message a step's actions arrive as.
pub const ACTIONS: &str = "actions";

/// The message a step whose policy failed arrives as.
pub const ACTIONS_FAILED: &str = "actions_failed";

/// The largest integer a JSON number holds exactly, `2^53`.
const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;

/// Why an `actions` or `actions_failed` message was refused.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ActionsError {
    /// The message has no `data` object.
    #[error("{message}: data is not an object")]
    NotAnObject {
        /// The message type.
        message: &'static str,
    },
    /// A field the message needs is absent or null.
    #[error("{message}: {field} is missing")]
    Missing {
        /// The message type.
        message: &'static str,
        /// The field.
        field: &'static str,
    },
    /// A field holds a value of the wrong kind or out of its range.
    #[error("{message}: {field} must be {expected}, got {got}")]
    Invalid {
        /// The message type.
        message: &'static str,
        /// The field.
        field: &'static str,
        /// What the field must hold.
        expected: &'static str,
        /// The value it held.
        got: String,
    },
}

/// A table of actions: one row per action, one column per actuator value,
/// row-major.
///
/// Never empty, and every row has the same number of columns.
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    values: Vec<f64>,
    rows: usize,
    columns: usize,
}

impl Chunk {
    /// The number of rows and of columns.
    pub fn shape(&self) -> (usize, usize) {
        (self.rows, self.columns)
    }

    /// The number of actions.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// The number of values in each action.
    pub fn columns(&self) -> usize {
        self.columns
    }

    /// Every value, row after row: `rows() * columns()` of them.
    pub fn as_slice(&self) -> &[f64] {
        &self.values
    }

    /// Row `i`, or `None` past the last one.
    pub fn row(&self, i: usize) -> Option<&[f64]> {
        (i < self.rows).then(|| &self.values[i * self.columns..(i + 1) * self.columns])
    }

    /// The rows, first to last.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &[f64]> {
        self.values.chunks_exact(self.columns)
    }
}

/// The actions a policy computed from one capture of the robot.
#[derive(Debug, Clone, PartialEq)]
pub struct Actions {
    /// The step that computed them, counted from 0 in the session.
    pub step: u64,
    /// The stamp of the capture the step observed, as the robot sent it.
    pub capture_time_us: i64,
    /// The episode the step ran in, numbered from 1 in the session as
    /// `episode_started` numbers it, or `None` from a model that runs no
    /// episodes.
    pub episode_id: Option<u64>,
    /// The actions. Row `i` is meant to play `i * dt_ms` after the capture.
    pub chunk: Chunk,
    /// Milliseconds between two consecutive rows; finite and above zero.
    pub dt_ms: f64,
    /// The name of each column, one per column, distinct and free of NUL
    /// characters, or `None` when the policy left them unnamed.
    pub names: Option<Vec<String>>,
    /// Anything else the policy returned with the chunk; empty when nothing.
    pub extra: Map<String, Value>,
    /// Milliseconds the policy took to compute the chunk.
    pub generate_ms: f64,
    /// Milliseconds from the runtime receiving the capture to sending the
    /// chunk, on the runtime's clock.
    pub observation_age_ms: f64,
    /// Milliseconds from the capture on the robot to the runtime sending the
    /// chunk, across the robot's clock and the runtime's by the clock offset
    /// the robot reported. `None` before the robot reported one, and from a
    /// runtime that does not send it.
    pub capture_to_action_ms: Option<f64>,
}

/// A step whose policy failed: its capture has no actions.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionsFailed {
    /// The step that failed, counted from 0 in the session.
    pub step: u64,
    /// The stamp of the capture the step observed, as the robot sent it.
    pub capture_time_us: i64,
    /// The error the policy raised.
    pub reason: String,
}

/// A message from the policy about one step.
#[derive(Debug, Clone, PartialEq)]
pub enum PolicyMessage {
    /// The step's actions.
    Actions(Actions),
    /// The step failed.
    Failed(ActionsFailed),
}

impl PolicyMessage {
    /// Parses a model message, `{"type": ..., "data": {...}}`.
    ///
    /// Returns `None` for a message of another type, which is not the
    /// policy's to answer.
    ///
    /// # Errors
    ///
    /// [`ActionsError`] when an `actions` or `actions_failed` message lacks a
    /// field or holds a value it cannot have: a step or stamp that is not an
    /// integer, a chunk that is empty, ragged or holds something other than
    /// numbers, a `dt_ms` that is not above zero, or `names` that do not name
    /// each column once or hold a NUL character, which a C string cannot carry.
    pub fn parse(message: &Value) -> Option<Result<PolicyMessage, ActionsError>> {
        let data = message.get("data").unwrap_or(&Value::Null);
        match message.get("type").and_then(Value::as_str)? {
            ACTIONS => Some(Actions::parse(data).map(PolicyMessage::Actions)),
            ACTIONS_FAILED => Some(ActionsFailed::parse(data).map(PolicyMessage::Failed)),
            _ => None,
        }
    }

    /// Reads the result of a stepped step requested with the capture stamped
    /// `capture_time_us`: the robot's side of a stepped session.
    ///
    /// The result's `data` is the `data` object of the `actions` message that
    /// every other connection receives for the same step, so it parses into
    /// the same [`Actions`] that message does, and the same a streamed step
    /// gives. A step whose policy failed carries the reason as its error
    /// instead, read as [`ActionsFailed`], whose `step` is the result's
    /// number counted from 0, as the policy counts its steps. Returns `None`
    /// for a step that ran and has no actions, as one of an episode that
    /// ended before its chunk was sent.
    ///
    /// # Errors
    ///
    /// As [`PolicyMessage::parse`]; also when `data` is not JSON, and when its
    /// `capture_time_us` is not `capture_time_us`, as the actions then answer
    /// another capture.
    pub fn from_step(
        capture_time_us: i64,
        output: &StepOutput,
    ) -> Option<Result<PolicyMessage, ActionsError>> {
        if let Some(reason) = &output.error {
            return Some(Ok(PolicyMessage::Failed(ActionsFailed {
                step: output.step.saturating_sub(1),
                capture_time_us,
                reason: reason.clone(),
            })));
        }
        let data = output.data.as_deref()?;
        Some(Actions::from_step_data(capture_time_us, data).map(PolicyMessage::Actions))
    }
}

impl Actions {
    /// Parses the `data` of an `actions` message.
    ///
    /// # Errors
    ///
    /// As [`PolicyMessage::parse`].
    pub fn parse(data: &Value) -> Result<Actions, ActionsError> {
        let fields = Fields::new(ACTIONS, data)?;
        let chunk = fields.chunk("chunk")?;
        let dt_ms = fields.number("dt_ms")?;
        if !(dt_ms.is_finite() && dt_ms > 0.0) {
            return Err(fields.invalid("dt_ms", "a finite number above zero", dt_ms));
        }
        let names = fields.names("names", chunk.columns)?;
        let extra = match fields.optional("extra") {
            None => Map::new(),
            Some(Value::Object(extra)) => extra.clone(),
            Some(other) => return Err(fields.invalid("extra", "an object", other)),
        };
        Ok(Actions {
            step: fields.unsigned("step")?,
            capture_time_us: fields.integer("capture_time_us")?,
            episode_id: fields.optional_unsigned("episode_id")?,
            chunk,
            dt_ms,
            names,
            extra,
            generate_ms: fields.number("generate_ms")?,
            observation_age_ms: fields.number("observation_age_ms")?,
            capture_to_action_ms: fields.optional_number("capture_to_action_ms")?,
        })
    }

    /// Parses the `data` of a stepped step's result, the JSON of an `actions`
    /// message's `data`, for the step requested with the capture stamped
    /// `capture_time_us`.
    fn from_step_data(capture_time_us: i64, data: &[u8]) -> Result<Actions, ActionsError> {
        let invalid = |field, expected, got: String| ActionsError::Invalid {
            message: ACTIONS,
            field,
            expected,
            got,
        };
        let data: Value = serde_json::from_slice(data)
            .map_err(|error| invalid("data", "a JSON object", error.to_string()))?;
        let actions = Actions::parse(&data)?;
        if actions.capture_time_us != capture_time_us {
            return Err(invalid(
                "capture_time_us",
                "the stamp of the capture the step was requested with",
                format!(
                    "{} for a step of {capture_time_us}",
                    actions.capture_time_us
                ),
            ));
        }
        Ok(actions)
    }
}

impl ActionsFailed {
    /// Parses the `data` of an `actions_failed` message.
    ///
    /// # Errors
    ///
    /// As [`PolicyMessage::parse`], and when `reason` is not a string.
    pub fn parse(data: &Value) -> Result<ActionsFailed, ActionsError> {
        let fields = Fields::new(ACTIONS_FAILED, data)?;
        let reason = match fields.required("reason")? {
            Value::String(reason) => reason.clone(),
            other => return Err(fields.invalid("reason", "a string", other)),
        };
        Ok(ActionsFailed {
            step: fields.unsigned("step")?,
            capture_time_us: fields.integer("capture_time_us")?,
            reason,
        })
    }
}

/// The fields of one message's `data`, read with the message named in every
/// error.
struct Fields<'a> {
    message: &'static str,
    data: &'a Map<String, Value>,
}

impl<'a> Fields<'a> {
    fn new(message: &'static str, data: &'a Value) -> Result<Self, ActionsError> {
        match data {
            Value::Object(data) => Ok(Fields { message, data }),
            _ => Err(ActionsError::NotAnObject { message }),
        }
    }

    fn optional(&self, field: &str) -> Option<&'a Value> {
        self.data.get(field).filter(|v| !v.is_null())
    }

    fn required(&self, field: &'static str) -> Result<&'a Value, ActionsError> {
        self.optional(field).ok_or(ActionsError::Missing {
            message: self.message,
            field,
        })
    }

    fn invalid(
        &self,
        field: &'static str,
        expected: &'static str,
        got: impl ToString,
    ) -> ActionsError {
        ActionsError::Invalid {
            message: self.message,
            field,
            expected,
            got: got.to_string(),
        }
    }

    fn number(&self, field: &'static str) -> Result<f64, ActionsError> {
        let value = self.required(field)?;
        value
            .as_f64()
            .ok_or_else(|| self.invalid(field, "a number", value))
    }

    /// An integer, sent as one or as a number with no fractional part.
    fn integer(&self, field: &'static str) -> Result<i64, ActionsError> {
        let value = self.required(field)?;
        as_integer(value).ok_or_else(|| self.invalid(field, "an integer", value))
    }

    fn unsigned(&self, field: &'static str) -> Result<u64, ActionsError> {
        let value = self.required(field)?;
        as_integer(value)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| self.invalid(field, "an integer of zero or more", value))
    }

    fn optional_number(&self, field: &'static str) -> Result<Option<f64>, ActionsError> {
        match self.optional(field) {
            None => Ok(None),
            Some(_) => self.number(field).map(Some),
        }
    }

    fn optional_unsigned(&self, field: &'static str) -> Result<Option<u64>, ActionsError> {
        match self.optional(field) {
            None => Ok(None),
            Some(_) => self.unsigned(field).map(Some),
        }
    }

    fn chunk(&self, field: &'static str) -> Result<Chunk, ActionsError> {
        let expected = "a non-empty list of rows of numbers, every row as long";
        let value = self.required(field)?;
        let rows = match value.as_array() {
            Some(rows) if !rows.is_empty() => rows,
            _ => return Err(self.invalid(field, expected, value)),
        };
        let columns = rows[0].as_array().map_or(0, Vec::len);
        if columns == 0 {
            return Err(self.invalid(field, expected, value));
        }
        let mut values = Vec::with_capacity(rows.len() * columns);
        for row in rows {
            match row.as_array() {
                Some(row) if row.len() == columns => {
                    for v in row {
                        values.push(
                            v.as_f64()
                                .ok_or_else(|| self.invalid(field, expected, value))?,
                        );
                    }
                }
                _ => return Err(self.invalid(field, expected, value)),
            }
        }
        Ok(Chunk {
            values,
            rows: rows.len(),
            columns,
        })
    }

    fn names(
        &self,
        field: &'static str,
        columns: usize,
    ) -> Result<Option<Vec<String>>, ActionsError> {
        let expected = "null or one distinct string per column, with no NUL character";
        let Some(value) = self.optional(field) else {
            return Ok(None);
        };
        let names: Option<Vec<String>> = value.as_array().and_then(|names| {
            names
                .iter()
                .map(|n| n.as_str().map(str::to_owned))
                .collect()
        });
        match names {
            Some(names)
                if names.len() == columns
                    && names.iter().all(|n| !n.contains('\0'))
                    && names
                        .iter()
                        .enumerate()
                        .all(|(i, n)| !names[..i].contains(n)) =>
            {
                Ok(Some(names))
            }
            _ => Err(self.invalid(field, expected, value)),
        }
    }
}

/// `value` as an integer: a JSON integer, or a finite number with no
/// fractional part that a JSON number holds exactly.
pub(crate) fn as_integer(value: &Value) -> Option<i64> {
    if let Some(n) = value.as_i64() {
        return Some(n);
    }
    let n = value.as_f64()?;
    (n.fract() == 0.0 && n.abs() <= MAX_EXACT_INTEGER).then_some(n as i64)
}

mod delivery;
mod order;

pub use delivery::{ActionsCallback, ActionsDelivery, StepActions, StopCallback};
pub use order::STEP_RESULT_WAIT;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn actions() -> Value {
        json!({"type": "actions", "data": {
            "step": 7,
            "capture_time_us": 1_712_345_678_901_i64,
            "episode_id": 2,
            "episode_step": 3,
            "chunk": [[0.1, 0.2], [0.15, 0.25], [0.2, 0.3]],
            "dt_ms": 20.0,
            "names": ["j0", "j1"],
            "extra": {"gripper": "open"},
            "generate_ms": 41.3,
            "observation_age_ms": 44.0,
        }})
    }

    fn with(field: &str, value: Value) -> Value {
        let mut message = actions();
        message["data"][field] = value;
        message
    }

    pub(crate) fn parse_actions(message: &Value) -> Result<Actions, ActionsError> {
        match PolicyMessage::parse(message).expect("an actions message") {
            Ok(PolicyMessage::Actions(actions)) => Ok(actions),
            Ok(other) => panic!("expected actions, got {other:?}"),
            Err(error) => Err(error),
        }
    }

    fn refused(message: &Value) -> &'static str {
        match parse_actions(message) {
            Err(ActionsError::Invalid { field, .. } | ActionsError::Missing { field, .. }) => field,
            other => panic!("expected a refused field, got {other:?}"),
        }
    }

    #[test]
    fn an_actions_message_parses_into_every_field() {
        let actions = parse_actions(&actions()).unwrap();
        assert_eq!(actions.step, 7);
        assert_eq!(actions.capture_time_us, 1_712_345_678_901);
        assert_eq!(actions.episode_id, Some(2));
        assert_eq!(actions.chunk.shape(), (3, 2));
        assert_eq!(actions.chunk.as_slice(), [0.1, 0.2, 0.15, 0.25, 0.2, 0.3]);
        assert_eq!(actions.chunk.row(1), Some(&[0.15, 0.25][..]));
        assert_eq!(actions.chunk.row(3), None);
        let rows: Vec<&[f64]> = actions.chunk.iter().collect();
        assert_eq!(rows, [&[0.1, 0.2][..], &[0.15, 0.25], &[0.2, 0.3]]);
        assert_eq!(actions.dt_ms, 20.0);
        assert_eq!(
            actions.names.as_deref(),
            Some(&["j0".into(), "j1".into()][..])
        );
        assert_eq!(
            actions.extra,
            *json!({"gripper": "open"}).as_object().unwrap()
        );
        assert_eq!(actions.generate_ms, 41.3);
        assert_eq!(actions.observation_age_ms, 44.0);
        assert_eq!(actions.capture_to_action_ms, None, "not sent");
    }

    #[test]
    fn capture_to_action_ms_is_read_when_sent_and_none_when_absent_or_null() {
        let sent = parse_actions(&with("capture_to_action_ms", json!(47.9))).unwrap();
        assert_eq!(sent.capture_to_action_ms, Some(47.9));
        // Before the robot reported its clock offset, the runtime sends null.
        let null = parse_actions(&with("capture_to_action_ms", Value::Null)).unwrap();
        assert_eq!(null.capture_to_action_ms, None);
        // An older runtime does not send it at all.
        assert_eq!(
            parse_actions(&actions()).unwrap().capture_to_action_ms,
            None
        );
        assert_eq!(
            refused(&with("capture_to_action_ms", json!("fast"))),
            "capture_to_action_ms"
        );
    }

    #[test]
    fn integers_arriving_as_json_numbers_are_read_exactly() {
        // The data channel has no integer type: a stamp near 2^53 still comes
        // back exact.
        let stamp = (1_i64 << 53) - 1;
        let mut message = with("step", json!(7.0));
        message["data"]["capture_time_us"] = json!(stamp as f64);
        let actions = parse_actions(&message).unwrap();
        assert_eq!(actions.step, 7);
        assert_eq!(actions.capture_time_us, stamp);

        // Whole numbers in the chunk and in dt_ms are numbers like any other.
        let actions = parse_actions(&with("chunk", json!([[1, 2], [3, 4]]))).unwrap();
        assert_eq!(actions.chunk.as_slice(), [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(
            parse_actions(&with("dt_ms", json!(20))).unwrap().dt_ms,
            20.0
        );
    }

    #[test]
    fn a_step_or_stamp_that_is_not_an_integer_is_refused() {
        for bad in [json!(7.5), json!("7"), json!(true), json!(1e300)] {
            assert_eq!(refused(&with("step", bad.clone())), "step", "{bad}");
            assert_eq!(
                refused(&with("capture_time_us", bad.clone())),
                "capture_time_us",
                "{bad}"
            );
        }
        assert_eq!(refused(&with("step", json!(-1))), "step");
        // A negative stamp is a stamp: the robot's clock is its own.
        assert_eq!(
            parse_actions(&with("capture_time_us", json!(-5.0)))
                .unwrap()
                .capture_time_us,
            -5
        );
    }

    #[test]
    fn a_missing_field_is_refused_by_name() {
        for field in [
            "step",
            "capture_time_us",
            "chunk",
            "dt_ms",
            "generate_ms",
            "observation_age_ms",
        ] {
            let mut message = actions();
            message["data"].as_object_mut().unwrap().remove(field);
            assert_eq!(
                parse_actions(&message),
                Err(ActionsError::Missing {
                    message: "actions",
                    field
                })
            );
        }
        assert_eq!(
            parse_actions(&json!({"type": "actions"})),
            Err(ActionsError::NotAnObject { message: "actions" })
        );
    }

    #[test]
    fn names_and_extra_may_be_absent() {
        let mut message = with("names", Value::Null);
        message["data"].as_object_mut().unwrap().remove("extra");
        let actions = parse_actions(&message).unwrap();
        assert_eq!(actions.names, None);
        assert!(actions.extra.is_empty());
    }

    #[test]
    fn a_chunk_that_is_empty_ragged_or_not_numbers_is_refused() {
        for bad in [
            json!([]),
            json!([[]]),
            json!([[1.0, 2.0], [3.0]]),
            json!([[1.0], [2.0, 3.0]]),
            json!([1.0, 2.0]),
            json!([[1.0, "2"]]),
            json!([[1.0, null]]),
            json!({"rows": []}),
        ] {
            assert_eq!(refused(&with("chunk", bad.clone())), "chunk", "{bad}");
        }
    }

    #[test]
    fn dt_ms_must_be_above_zero() {
        for bad in [json!(0.0), json!(-20.0), json!("20")] {
            assert_eq!(refused(&with("dt_ms", bad.clone())), "dt_ms", "{bad}");
        }
    }

    #[test]
    fn names_must_name_each_column_once() {
        for bad in [
            json!(["j0"]),
            json!(["j0", "j1", "j2"]),
            json!(["j0", "j0"]),
            json!(["j0", 1]),
            json!("j0,j1"),
            json!(["joint\u{0}1", "j1"]),
        ] {
            assert_eq!(refused(&with("names", bad.clone())), "names", "{bad}");
        }
    }

    #[test]
    fn episode_id_is_absent_from_a_model_without_episodes_and_an_integer_otherwise() {
        let mut message = actions();
        message["data"]
            .as_object_mut()
            .unwrap()
            .remove("episode_id");
        assert_eq!(parse_actions(&message).unwrap().episode_id, None);
        assert_eq!(
            parse_actions(&with("episode_id", json!(4.0)))
                .unwrap()
                .episode_id,
            Some(4)
        );
        for bad in [json!(-1), json!(1.5), json!("2")] {
            assert_eq!(
                refused(&with("episode_id", bad.clone())),
                "episode_id",
                "{bad}"
            );
        }
    }

    #[test]
    fn extra_must_be_an_object() {
        assert_eq!(refused(&with("extra", json!([1]))), "extra");
    }

    #[test]
    fn actions_failed_parses_with_its_reason() {
        let message = json!({"type": "actions_failed", "data": {
            "step": 8.0, "capture_time_us": 1_712_345_678_934_i64,
            "reason": "RuntimeError: out of memory",
        }});
        assert_eq!(
            PolicyMessage::parse(&message),
            Some(Ok(PolicyMessage::Failed(ActionsFailed {
                step: 8,
                capture_time_us: 1_712_345_678_934,
                reason: "RuntimeError: out of memory".into(),
            })))
        );
        let mut message = message;
        message["data"]["reason"] = json!(3);
        assert!(matches!(
            PolicyMessage::parse(&message),
            Some(Err(ActionsError::Invalid {
                field: "reason",
                ..
            }))
        ));
    }

    /// The result of a stepped step as the robot that requested it reads it:
    /// `data` is the JSON of the `actions` message's `data`, as the runtime
    /// encodes it.
    pub(crate) fn step_output(data: Option<&Value>, error: Option<&str>) -> StepOutput {
        StepOutput {
            step: 8,
            tracks: Vec::new(),
            elapsed: 0.041,
            files: Vec::new(),
            error: error.map(str::to_owned),
            data: data.map(|data| serde_json::to_vec(data).unwrap()),
        }
    }

    fn from_step(capture_time_us: i64, output: &StepOutput) -> Result<Actions, ActionsError> {
        match PolicyMessage::from_step(capture_time_us, output).expect("a step with actions") {
            Ok(PolicyMessage::Actions(actions)) => Ok(actions),
            Ok(other) => panic!("expected actions, got {other:?}"),
            Err(error) => Err(error),
        }
    }

    #[test]
    fn a_step_result_and_the_broadcast_give_the_actions_of_a_streamed_step() {
        // Streamed: every connection gets the `actions` message. Stepped: the
        // requester reads its data in the step's result, and everyone else,
        // an operator among them, gets that same message.
        let message = actions();
        let streamed = parse_actions(&message).unwrap();
        let stamp = streamed.capture_time_us;
        let stepped = from_step(stamp, &step_output(Some(&message["data"]), None)).unwrap();
        let broadcast = parse_actions(&message).unwrap();
        assert_eq!(stepped, streamed);
        assert_eq!(broadcast, streamed);
        // The step is the policy's, from the data, not the result's number.
        assert_eq!(stepped.step, 7);
    }

    #[test]
    fn a_step_results_data_keeps_every_bit_of_its_numbers() {
        // A stepped step's data arrives as JSON text; the closest double to
        // each number is read back, as a streamed step's double arrives as is.
        let joint = 14.0 * 0.1;
        assert_ne!(joint, 1.4);
        let mut message = actions();
        message["data"]["extra"] = json!({ "joints": [joint] });
        let stamp = parse_actions(&message).unwrap().capture_time_us;
        let stepped = from_step(stamp, &step_output(Some(&message["data"]), None)).unwrap();
        assert_eq!(stepped.extra["joints"][0].as_f64(), Some(joint));
    }

    #[test]
    fn a_step_results_data_follows_the_rules_of_an_actions_message() {
        // Integers arriving as JSON numbers, as in the message.
        let mut message = with("step", json!(7.0));
        message["data"]["capture_time_us"] = json!(1_712_345_678_901.0);
        let read = from_step(
            1_712_345_678_901,
            &step_output(Some(&message["data"]), None),
        );
        assert_eq!(read.unwrap().step, 7);

        let ragged = with("chunk", json!([[1.0], [2.0, 3.0]]));
        assert!(matches!(
            from_step(1_712_345_678_901, &step_output(Some(&ragged["data"]), None)),
            Err(ActionsError::Invalid { field: "chunk", .. })
        ));
        let mut missing = actions();
        missing["data"].as_object_mut().unwrap().remove("dt_ms");
        assert_eq!(
            from_step(
                1_712_345_678_901,
                &step_output(Some(&missing["data"]), None)
            ),
            Err(ActionsError::Missing {
                message: "actions",
                field: "dt_ms"
            })
        );
    }

    #[test]
    fn a_step_result_that_is_not_json_or_answers_another_capture_is_refused() {
        let mut output = step_output(None, None);
        output.data = Some(b"\x00not json".to_vec());
        assert!(matches!(
            from_step(1, &output),
            Err(ActionsError::Invalid { field: "data", .. })
        ));
        let output = step_output(Some(&actions()["data"]), None);
        assert!(matches!(
            from_step(1_712_345_678_902, &output),
            Err(ActionsError::Invalid {
                field: "capture_time_us",
                ..
            })
        ));
    }

    #[test]
    fn a_step_whose_policy_failed_is_read_as_actions_failed() {
        let output = step_output(None, Some("RuntimeError: out of memory"));
        assert_eq!(
            PolicyMessage::from_step(1_712_345_678_934, &output),
            Some(Ok(PolicyMessage::Failed(ActionsFailed {
                step: 7,
                capture_time_us: 1_712_345_678_934,
                reason: "RuntimeError: out of memory".into(),
            })))
        );
    }

    #[test]
    fn a_step_with_no_actions_hands_nothing_on() {
        assert_eq!(PolicyMessage::from_step(1, &step_output(None, None)), None);
    }

    #[test]
    fn a_message_of_another_type_is_not_the_policys() {
        assert_eq!(
            PolicyMessage::parse(&json!({"type": "joined", "data": {}})),
            None
        );
        assert_eq!(PolicyMessage::parse(&json!({"data": {}})), None);
    }
}
