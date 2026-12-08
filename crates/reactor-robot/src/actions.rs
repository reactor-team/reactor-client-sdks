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
//! ([`PendingError`]).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::thread;

use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures::executor::block_on;
use futures::future::Either;
use futures::{future, StreamExt};
use reactor_core::error::CoreError;
use reactor_core::events::ReactorEvent;
use reactor_core::reactor::Reactor;
use reactor_core::state::ReactorStatus;
use reactor_core::step::StepOutput;
use serde_json::{Map, Value};

use crate::episode::{EpisodeMessage, EpisodeState, EpisodeTracker};
use crate::hold::{policy_disabled, HoldMonitor, HoldReason};
use crate::pending::{PendingCaptures, PendingError};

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

/// The callback actions are handed to.
pub type ActionsCallback = Arc<dyn Fn(Actions) + Send + Sync + 'static>;

/// Hands the actions of a robot's session to its callback, on one thread.
///
/// The thread reads the core client's events in order, parses each `actions`
/// message and calls the callback with it, so calls follow the order the
/// messages arrived and never overlap. A malformed `actions` message and every
/// `actions_failed` are logged and not handed on. Each episode boundary is
/// told to the episode tracker as it comes, and actions the tracker does not
/// admit, of an episode that ended or of one before the running one, are
/// dropped; those it admits are counted as steps of their episode. Each
/// message also answers the captures sent with
/// [`Robot::send`](crate::Robot::send) that wait for it, before the callback
/// runs, and the session ending ends every capture still waiting.
///
/// Every chunk handed on ends the robot's hold, before the callback runs;
/// an `actions_failed`, the session leaving ready after it was, the running
/// episode's end and a `robot_status` with the policy off each start one
/// ([`hold`](crate::hold)). A callback that panics is logged and delivery
/// goes on with the next message. The thread ends when the core client is
/// dropped.
///
/// The actions of a stepped step, read from its result and handed in through
/// [`ActionsDelivery::step_actions`], are delivered in turn with the events,
/// under the same rules.
pub struct ActionsDelivery {
    callback: Arc<Mutex<Option<ActionsCallback>>>,
    player: Arc<Mutex<Player>>,
    stop_player: Arc<Mutex<Option<StopCallback>>>,
    newest_step: Arc<Mutex<Option<u64>>>,
    episodes: Arc<EpisodeTracker>,
    pending: Arc<PendingCaptures>,
    steps: StepActions,
}

/// Hands the results of a stepped robot's steps to its actions thread, which
/// delivers the actions each one holds as it does an `actions` message.
#[derive(Clone)]
pub struct StepActions {
    sender: UnboundedSender<StepCompletion>,
}

/// A policy message as read, or why it was refused.
type PolicyResult = Result<PolicyMessage, ActionsError>;

/// How a stepped step ended, for the capture it was requested with.
struct StepCompletion {
    /// The stamp of the capture the step was requested with.
    capture_time_us: i64,
    outcome: StepOutcome,
    /// Whether the core counted a result for the step as it arrived: one
    /// the model answered, refused or failed did; a request never sent, or
    /// lost before its answer, did not.
    counted: bool,
}

/// What a stepped step ended with.
enum StepOutcome {
    /// Its result, read as the policy's message, or why it was refused.
    Policy(PolicyResult),
    /// Its result held no actions.
    NoActions,
    /// Its request was refused, or its result never came.
    RequestFailed(String),
}

impl StepActions {
    /// Reads the result of the step requested with the capture stamped
    /// `capture_time_us` ([`PolicyMessage::from_step`]) and hands what it
    /// holds to the actions thread: its actions or its failure, or, for a
    /// result with none or with actions refused, that the capture gets none.
    /// Once the thread ended, with its core client, nothing is handed on.
    pub fn deliver(&self, capture_time_us: i64, output: &StepOutput) {
        let outcome = match PolicyMessage::from_step(capture_time_us, output) {
            Some(policy) => StepOutcome::Policy(policy),
            None => StepOutcome::NoActions,
        };
        self.send(capture_time_us, outcome, true);
    }

    /// Tells the actions thread that the step requested with the capture
    /// stamped `capture_time_us` failed with `error`: refused, or lost
    /// before its result came, so the capture gets no actions.
    pub fn fail(&self, capture_time_us: i64, error: &CoreError) {
        // A step the model answered, refused or failed, still had its result
        // counted where the core received it.
        let counted = matches!(
            error,
            CoreError::StepRefused { .. }
                | CoreError::StepNotReady { .. }
                | CoreError::StepResultTooLarge { .. }
                | CoreError::StepCommandFailed { .. }
                | CoreError::StepSessionEnded { .. }
        );
        self.send(
            capture_time_us,
            StepOutcome::RequestFailed(error.to_string()),
            counted,
        );
    }

    fn send(&self, capture_time_us: i64, outcome: StepOutcome, counted: bool) {
        // Fails only once the thread is gone, with nobody left to tell.
        let _ = self.sender.unbounded_send(StepCompletion {
            capture_time_us,
            outcome,
            counted,
        });
    }
}

impl ActionsDelivery {
    /// Starts the thread on `events`, a subscription to the core client,
    /// telling `holds` of each chunk and each reason to hold while it lives.
    ///
    /// # Panics
    ///
    /// When the operating system cannot start a thread, as
    /// [`std::thread::spawn`] does.
    pub fn start(
        events: UnboundedReceiver<ReactorEvent>,
        holds: Weak<HoldMonitor>,
    ) -> ActionsDelivery {
        Self::start_with(events, None, holds)
    }

    /// Starts the thread on a subscription to `reactor` that reads its step
    /// results and its events in the order the data channel delivered them.
    ///
    /// A step's result reaches this thread through the step's own future,
    /// after its events may have: the subscription's tap notes, for each
    /// event, how many step results the core had received, and the thread
    /// hands those on before the event. A result whose step was dropped
    /// unread is waited for at most [`STEP_RESULT_WAIT`].
    pub fn start_ordered(reactor: &Arc<Reactor>, holds: Weak<HoldMonitor>) -> ActionsDelivery {
        let arrivals: Arc<Mutex<VecDeque<u64>>> = Arc::default();
        let noted = Arc::clone(&arrivals);
        let core = Arc::downgrade(reactor);
        let events = reactor.subscribe_tapped(Box::new(move |_event| {
            let received = core.upgrade().map_or(0, |r| r.step_results_received());
            noted.lock().unwrap().push_back(received);
        }));
        Self::start_with(events, Some(arrivals), holds)
    }

    fn start_with(
        events: UnboundedReceiver<ReactorEvent>,
        arrivals: Option<Arc<Mutex<VecDeque<u64>>>>,
        holds: Weak<HoldMonitor>,
    ) -> ActionsDelivery {
        let callback = Arc::new(Mutex::new(None));
        let player = Arc::new(Mutex::new(Player::default()));
        let stop_player = Arc::new(Mutex::new(None));
        let newest_step = Arc::new(Mutex::new(None));
        let episodes = Arc::new(EpisodeTracker::default());
        let pending = Arc::new(PendingCaptures::default());
        let slots = Slots {
            callback: Arc::clone(&callback),
            player: Arc::clone(&player),
            stop_player: Arc::clone(&stop_player),
            newest_step: Arc::clone(&newest_step),
            holds,
        };
        let tracker = Arc::clone(&episodes);
        let captures = Arc::clone(&pending);
        let (sender, steps) = mpsc::unbounded();
        thread::Builder::new()
            .name("reactor-robot-actions".into())
            .spawn(move || {
                let mut order = StepOrder {
                    arrivals,
                    read: 0,
                    offset: 0,
                };
                deliver(events, steps, &mut order, &slots, &tracker, &captures)
            })
            .expect("failed to start the robot's actions thread");
        ActionsDelivery {
            callback,
            player,
            stop_player,
            newest_step,
            episodes,
            pending,
            steps: StepActions { sender },
        }
    }

    /// What hands the results of a stepped robot's steps to this thread.
    pub fn step_actions(&self) -> StepActions {
        self.steps.clone()
    }

    /// The captures waiting for their actions, for the robot to note each one
    /// it sends.
    pub(crate) fn pending(&self) -> &Arc<PendingCaptures> {
        &self.pending
    }

    /// The episodes as this thread follows them, for the robot to tell of a
    /// boundary it learned first and to read which episode runs.
    pub fn episodes(&self) -> &Arc<EpisodeTracker> {
        &self.episodes
    }

    /// Sets the callback, replacing the one set before. Actions that arrive
    /// while none is set are dropped.
    pub fn set(&self, callback: ActionsCallback) {
        *self.callback.lock().unwrap() = Some(callback);
    }

    /// Sets what plays the actions, replacing what was set before: handed
    /// each chunk the callback is, right before it, so a slow callback never
    /// delays the playback ([`execute`](crate::execute)).
    pub fn set_player(&self, player: ActionsCallback) {
        self.player.lock().unwrap().play = Some(player);
    }

    /// Stops handing chunks to the player until the session is ready again,
    /// after it stopped being ready: for a disconnect the robot asked for.
    ///
    /// Once this returns, the player is offered no chunk, not even one this
    /// thread already took for the connection that ends: a chunk being
    /// handed on when it is called has been by then. The player is offered
    /// chunks again after the next status that is not ready is followed by
    /// one that is, so a ready status of the connection that ends, still
    /// queued, does not reopen it.
    pub fn close_player(&self) {
        self.player.lock().unwrap().gate = Gate::Closed;
    }

    /// Sets what drops everything the player queued, called on this thread
    /// when the session stops being ready, after every chunk that came
    /// before it was handed on, so nothing plays while disconnected.
    pub fn set_stop_player(&self, stop: StopCallback) {
        *self.stop_player.lock().unwrap() = Some(stop);
    }

    /// The step of the newest chunk handed on since [`ActionsDelivery::forget_steps`],
    /// if any.
    pub fn newest_step(&self) -> Option<u64> {
        *self.newest_step.lock().unwrap()
    }

    /// Forgets the steps handed on, for a new session, whose steps count
    /// from 0 again.
    pub fn forget_steps(&self) {
        self.newest_step.lock().unwrap().take();
    }
}

/// What drops everything a player queued.
pub type StopCallback = Arc<dyn Fn() + Send + Sync + 'static>;

/// What the actions thread hands each chunk to.
struct Slots {
    callback: Arc<Mutex<Option<ActionsCallback>>>,
    player: Arc<Mutex<Player>>,
    stop_player: Arc<Mutex<Option<StopCallback>>>,
    /// The step of the newest chunk handed on.
    newest_step: Arc<Mutex<Option<u64>>>,
    /// What follows the robot's holds.
    holds: Weak<HoldMonitor>,
}

impl Slots {
    fn hold(&self, reason: HoldReason, detail: Option<String>) {
        if let Some(holds) = self.holds.upgrade() {
            holds.hold(reason, detail);
        }
    }
}

/// What plays the actions, and whether it may be offered a chunk now.
#[derive(Default)]
struct Player {
    play: Option<ActionsCallback>,
    gate: Gate,
}

/// Whether the player may be offered a chunk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Gate {
    /// Every chunk is offered.
    #[default]
    Open,
    /// [`ActionsDelivery::close_player`] closed it: no chunk is offered.
    Closed,
    /// Still closed, but the session stopped being ready since it was: the
    /// next ready status opens it.
    Rearmed,
}

/// Calls `callback` with `actions`, logging a panic instead of letting it end
/// the actions thread, so a later chunk still reaches the callback set then.
fn call_guarded(callback: &ActionsCallback, actions: Actions) {
    let call = std::panic::AssertUnwindSafe(|| callback(actions));
    if std::panic::catch_unwind(call).is_err() {
        log::error!("the actions callback panicked; delivery goes on with the next chunk");
    }
}

/// The step results the actions thread read, against those the core had
/// received when each event was dispatched.
struct StepOrder {
    /// For each event not read yet, in order, the step results the core had
    /// received when it was dispatched; `None` without a tapped subscription.
    arrivals: Option<Arc<Mutex<VecDeque<u64>>>>,
    /// Step results read.
    read: u64,
    /// The core's count minus the results read once they lined up: results
    /// whose step was dropped unread, and results told of with no counted
    /// result behind them, move it.
    offset: i64,
}

/// The actions thread: one event or step result at a time, until the core
/// client is gone, each event after the step results that came before it.
fn deliver(
    mut events: UnboundedReceiver<ReactorEvent>,
    mut steps: UnboundedReceiver<StepCompletion>,
    order: &mut StepOrder,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    // Whether this thread saw the session ready and not lost since.
    let mut ready = false;
    let mut steps_open = true;
    loop {
        let event = if steps_open {
            match block_on(future::select(events.next(), steps.next())) {
                Either::Left((Some(event), _)) => event,
                Either::Left((None, _)) => break,
                Either::Right((Some(step), _)) => {
                    read_step(step, ready, order, slots, episodes, pending);
                    continue;
                }
                Either::Right((None, _)) => {
                    steps_open = false;
                    continue;
                }
            }
        } else {
            match block_on(events.next()) {
                Some(event) => event,
                None => break,
            }
        };
        let before = order
            .arrivals
            .as_ref()
            .map(|a| a.lock().unwrap().pop_front());
        if let Some(Some(received)) = before {
            take_steps_before(received, ready, &mut steps, order, slots, episodes, pending);
            if matches!(event, ReactorEvent::StatusChanged(ReactorStatus::Ready)) {
                // A new connection: whatever the last one left unmatched, the
                // counts line up again from here.
                order.offset = received as i64 - order.read as i64;
            }
        }
        let message = match event {
            ReactorEvent::Message(message) => message,
            ReactorEvent::StatusChanged(ReactorStatus::Ready) => {
                ready = true;
                let mut player = slots.player.lock().unwrap();
                if player.gate == Gate::Rearmed {
                    player.gate = Gate::Open;
                }
                continue;
            }
            ReactorEvent::StatusChanged(_) => {
                // Only the loss of a session that was ready ends the captures
                // sent on it and stops the executor: a status of its connect,
                // read late, does neither.
                let lost = std::mem::take(&mut ready);
                if lost {
                    pending.disconnect();
                }
                {
                    let mut player = slots.player.lock().unwrap();
                    if player.gate == Gate::Closed {
                        player.gate = Gate::Rearmed;
                    }
                }
                if lost {
                    let stop = slots.stop_player.lock().unwrap().clone();
                    if let Some(stop) = stop {
                        stop();
                    }
                    slots.hold(HoldReason::Disconnected, None);
                }
                continue;
            }
            _ => continue,
        };
        match EpisodeMessage::parse(&message) {
            Some(Ok(boundary)) => {
                episodes.observe(&boundary);
                // Only the end of the newest episode: one that ended before
                // another started holds nothing up.
                if let EpisodeMessage::Ended(ended) = &boundary {
                    if episodes.state() == EpisodeState::Ended(ended.id) {
                        let detail = format!("episode {} ended as {}", ended.id, ended.result);
                        slots.hold(HoldReason::EpisodeEnded, Some(detail));
                    }
                }
            }
            Some(Err(error)) => log::warn!("refused an episode boundary from the policy: {error}"),
            None => {}
        }
        if policy_disabled(&message) {
            slots.hold(HoldReason::PolicyDisabled, None);
        }
        if let Some(policy) = PolicyMessage::parse(&message) {
            hand_on(policy, slots, episodes, pending);
        }
    }
    pending.disconnect();
}

/// How long the actions thread waits, before an event, for a step result
/// the core received before it: one whose step was dropped unread never
/// comes, and the thread goes on without it.
pub const STEP_RESULT_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Reads and hands on the step results the core had received, `received`,
/// before the event about to be handled.
fn take_steps_before(
    received: u64,
    ready: bool,
    steps: &mut UnboundedReceiver<StepCompletion>,
    order: &mut StepOrder,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    let deadline = std::time::Instant::now() + STEP_RESULT_WAIT;
    while (order.read as i64 + order.offset) < received as i64 {
        match steps.try_recv() {
            Ok(step) => read_step(step, ready, order, slots, episodes, pending),
            Err(mpsc::TryRecvError::Closed) => return,
            Err(mpsc::TryRecvError::Empty) if std::time::Instant::now() < deadline => {
                // Received by the core, on its way through the step's future.
                thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(mpsc::TryRecvError::Empty) => {
                log::debug!("a step result the core received never reached the actions thread");
                order.offset = received as i64 - order.read as i64;
                return;
            }
        }
    }
}

/// Reads how one stepped step ended: counts it among the results read when
/// the core counted its result, and hands it on while the session is ready.
///
/// A step's completion comes on a channel of its own, so one can be read
/// after the disconnect that followed it: it is dropped then, as a lost
/// session never plays a chunk, and the disconnect already ended the wait
/// of its capture.
fn read_step(
    step: StepCompletion,
    ready: bool,
    order: &mut StepOrder,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    if step.counted {
        order.read += 1;
    }
    if ready {
        complete_step(step, slots, episodes, pending);
    } else {
        log::debug!("dropped a step's result read while the session was not ready");
    }
}

/// Hands on how a stepped step ended: what its result said, as a message
/// would, or, when it gave no actions, why, to the capture it was requested
/// with.
fn complete_step(
    step: StepCompletion,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    let capture_time_us = step.capture_time_us;
    let error = match step.outcome {
        StepOutcome::Policy(Err(error)) => {
            log::warn!("refused the result of the step of capture {capture_time_us} us: {error}");
            PendingError::InvalidResponse {
                capture_time_us,
                error,
            }
        }
        StepOutcome::Policy(policy) => return hand_on(policy, slots, episodes, pending),
        StepOutcome::NoActions => PendingError::NoActions { capture_time_us },
        StepOutcome::RequestFailed(reason) => PendingError::RequestFailed {
            capture_time_us,
            reason,
        },
    };
    pending.end_without_actions(capture_time_us, error);
}

/// Hands on what the policy said of one step, whether it arrived as a
/// message or in a step's result.
fn hand_on(
    policy: PolicyResult,
    slots: &Slots,
    episodes: &EpisodeTracker,
    pending: &PendingCaptures,
) {
    match policy {
        Ok(PolicyMessage::Actions(actions)) if !episodes.admits(actions.episode_id) => {
            pending.drop_other_episode(&actions);
            log::debug!(
                "dropped the actions of step {}: episode {:?} is not the one running ({:?})",
                actions.step,
                actions.episode_id,
                episodes.state()
            );
        }
        Ok(PolicyMessage::Actions(actions)) => {
            pending.answer(&actions);
            // The newest step of the session, as the model only takes a
            // report on its newest: a late or repeated older chunk keeps it.
            let mut newest = slots.newest_step.lock().unwrap();
            *newest = Some(newest.map_or(actions.step, |n| n.max(actions.step)));
            drop(newest);
            if let Some(holds) = slots.holds.upgrade() {
                holds.chunk(&actions);
            }
            // Called under the lock, so once close_player returns no chunk
            // reaches the player until it is opened again.
            let played = {
                let player = slots.player.lock().unwrap();
                match (&player.play, player.gate) {
                    (Some(play), Gate::Open) => {
                        play(actions.clone());
                        true
                    }
                    _ => false,
                }
            };
            // Taken out of the lock, so the callback may set another.
            let current = slots.callback.lock().unwrap().clone();
            let episode_id = actions.episode_id;
            let taken = played || current.is_some();
            if let Some(current) = current {
                call_guarded(&current, actions);
            }
            // Counted once the callback returned, so a robot waiting for
            // an episode's last step finds it played; actions neither the
            // player nor a callback took were not played, and do not count.
            if let (true, Some(id)) = (taken, episode_id) {
                episodes.count_step(id);
            }
        }
        Ok(PolicyMessage::Failed(failed)) => {
            pending.fail(&failed);
            let detail = format!("step {}: {}", failed.step, failed.reason);
            slots.hold(HoldReason::ActionsFailed, Some(detail));
            log::warn!(
                "the policy failed on step {} (capture {} us): {}",
                failed.step,
                failed.capture_time_us,
                failed.reason
            );
        }
        Err(error) => log::warn!("refused a message from the policy: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_callback_that_panics_never_stops_delivery() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = Arc::new(ActionsDelivery::start(rx, Weak::new()));
        let (seen_tx, seen) = std::sync::mpsc::channel();
        let replace = Arc::clone(&delivery);
        delivery.set(Arc::new(move |_| {
            let seen_tx = seen_tx.clone();
            replace.set(Arc::new(move |actions: Actions| {
                seen_tx.send(actions.step).unwrap();
            }));
            panic!("the first callback panics after setting its replacement");
        }));
        tx.unbounded_send(ReactorEvent::Message(actions())).unwrap();
        let mut second = actions();
        second["data"]["step"] = json!(8);
        tx.unbounded_send(ReactorEvent::Message(second)).unwrap();

        let wait = std::time::Duration::from_secs(5);
        assert_eq!(seen.recv_timeout(wait).unwrap(), 8);
    }

    fn actions() -> Value {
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

    #[test]
    fn the_player_is_stopped_after_the_chunks_before_a_lost_session() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let played = Arc::clone(&seen);
        delivery.set_player(Arc::new(move |actions: Actions| {
            played
                .lock()
                .unwrap()
                .push(format!("play {}", actions.step));
        }));
        let stopped = Arc::clone(&seen);
        delivery.set_stop_player(Arc::new(move || {
            stopped.lock().unwrap().push("stop".into())
        }));

        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Ready))
            .unwrap();
        tx.unbounded_send(ReactorEvent::Message(actions())).unwrap();
        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Disconnected))
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while seen.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(*seen.lock().unwrap(), ["play 7", "stop"]);
    }

    #[test]
    fn a_closed_player_is_offered_nothing_until_a_new_connection_is_ready() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        let offered = Arc::new(Mutex::new(Vec::new()));
        let player = Arc::clone(&offered);
        delivery.set_player(Arc::new(move |actions: Actions| {
            player.lock().unwrap().push(actions.step);
        }));
        // The callback holds the actions thread on step 7, with step 8 queued
        // behind it, while the robot disconnects.
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let (seen_tx, seen) = std::sync::mpsc::channel();
        delivery.set(Arc::new(move |actions: Actions| {
            if actions.step == 7 {
                entered_tx.send(()).unwrap();
                released.lock().unwrap().recv().unwrap();
            }
            seen_tx.send(actions.step).unwrap();
        }));
        let step = |step: u64| {
            let mut message = actions();
            message["data"]["step"] = json!(step);
            ReactorEvent::Message(message)
        };
        let status = |status| ReactorEvent::StatusChanged(status);
        let wait = std::time::Duration::from_secs(5);

        tx.unbounded_send(step(7)).unwrap();
        tx.unbounded_send(step(8)).unwrap();
        entered.recv_timeout(wait).unwrap();
        delivery.close_player();
        release.send(()).unwrap();
        // A ready status of the connection that ended does not reopen it.
        tx.unbounded_send(status(ReactorStatus::Ready)).unwrap();
        tx.unbounded_send(step(9)).unwrap();
        tx.unbounded_send(status(ReactorStatus::Disconnected))
            .unwrap();
        tx.unbounded_send(status(ReactorStatus::Connecting))
            .unwrap();
        tx.unbounded_send(status(ReactorStatus::Ready)).unwrap();
        tx.unbounded_send(step(10)).unwrap();

        let steps: Vec<u64> = (0..4).map(|_| seen.recv_timeout(wait).unwrap()).collect();
        assert_eq!(steps, [7, 8, 9, 10]);
        assert_eq!(*offered.lock().unwrap(), [7, 10]);
    }

    #[test]
    fn an_older_chunk_after_a_newer_one_keeps_the_newest_step() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        for step in [5, 3] {
            let mut message = actions();
            message["data"]["step"] = json!(step);
            tx.unbounded_send(ReactorEvent::Message(message)).unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while delivery.newest_step().is_none() && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(delivery.newest_step(), Some(5));
    }

    /// The wait of a capture whose step ended with `end`, told to a ready
    /// actions thread.
    fn step_ends(stamp: i64, end: impl FnOnce(&StepActions)) -> Result<Actions, PendingError> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Ready))
            .unwrap();
        // A chunk of an older capture, read once the thread read the session
        // ready: step outcomes come on a stream of their own, and one read
        // before that would be dropped.
        let mut older = actions();
        older["data"]["capture_time_us"] = json!(stamp - 1);
        tx.unbounded_send(ReactorEvent::Message(older)).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while delivery.newest_step().is_none() && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let waiting = delivery.pending().register(stamp);
        end(&delivery.step_actions());
        waiting.result(Some(std::time::Duration::from_secs(5)))
    }

    #[test]
    fn a_step_whose_result_holds_no_actions_ends_its_captures_wait() {
        let stamp = 1_712_345_678_901;
        assert_eq!(
            step_ends(stamp, |steps| steps
                .deliver(stamp, &step_output(None, None))),
            Err(PendingError::NoActions {
                capture_time_us: stamp
            })
        );
    }

    #[test]
    fn a_step_whose_actions_are_refused_ends_its_captures_wait() {
        // The result answers another capture than the one it was requested with.
        let message = actions();
        let stamp = message["data"]["capture_time_us"].as_i64().unwrap() + 1;
        let outcome = step_ends(stamp, |steps| {
            steps.deliver(stamp, &step_output(Some(&message["data"]), None))
        });
        assert!(
            matches!(
                outcome,
                Err(PendingError::InvalidResponse {
                    capture_time_us,
                    error: ActionsError::Invalid {
                        field: "capture_time_us",
                        ..
                    },
                }) if capture_time_us == stamp
            ),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_step_whose_request_failed_ends_its_captures_wait() {
        let stamp = 1_712_345_678_901;
        let error = CoreError::InvalidState("not connected".into());
        assert_eq!(
            step_ends(stamp, |steps| steps.fail(stamp, &error)),
            Err(PendingError::RequestFailed {
                capture_time_us: stamp,
                reason: error.to_string()
            })
        );
    }

    #[test]
    fn a_step_result_read_after_the_session_was_lost_is_not_played() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let delivery = ActionsDelivery::start(rx, Weak::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let played = Arc::clone(&seen);
        delivery.set_player(Arc::new(move |actions: Actions| {
            played
                .lock()
                .unwrap()
                .push(format!("play {}", actions.step));
        }));
        let stopped = Arc::clone(&seen);
        delivery.set_stop_player(Arc::new(move || {
            stopped.lock().unwrap().push("stop".into())
        }));

        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Ready))
            .unwrap();
        tx.unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Disconnected))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while seen.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let message = actions();
        let stamp = message["data"]["capture_time_us"].as_i64().unwrap();
        delivery
            .step_actions()
            .deliver(stamp, &step_output(Some(&message["data"]), None));
        thread::sleep(std::time::Duration::from_millis(50));

        assert_eq!(*seen.lock().unwrap(), ["stop"]);
    }

    /// A thread whose events come with the step results the core had
    /// received before each, as a tapped subscription notes them.
    /// The event sender, the noted arrivals, the thread, and what it played.
    type Ordered = (
        UnboundedSender<ReactorEvent>,
        Arc<Mutex<VecDeque<u64>>>,
        ActionsDelivery,
        Arc<Mutex<Vec<String>>>,
    );

    fn ordered() -> Ordered {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let arrivals: Arc<Mutex<VecDeque<u64>>> = Arc::default();
        let delivery = ActionsDelivery::start_with(rx, Some(Arc::clone(&arrivals)), Weak::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let played = Arc::clone(&seen);
        delivery.set_player(Arc::new(move |actions: Actions| {
            played
                .lock()
                .unwrap()
                .push(format!("play {}", actions.step));
        }));
        let stopped = Arc::clone(&seen);
        delivery.set_stop_player(Arc::new(move || {
            stopped.lock().unwrap().push("stop".into())
        }));
        (tx, arrivals, delivery, seen)
    }

    fn dispatch(
        tx: &UnboundedSender<ReactorEvent>,
        arrivals: &Mutex<VecDeque<u64>>,
        event: ReactorEvent,
        results_before: u64,
    ) {
        arrivals.lock().unwrap().push_back(results_before);
        tx.unbounded_send(event).unwrap();
    }

    fn wait_until(seen: &Mutex<Vec<String>>, len: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while seen.lock().unwrap().len() < len && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_step_result_received_before_a_disconnect_plays_before_it_is_handled() {
        let (tx, arrivals, delivery, seen) = ordered();
        dispatch(
            &tx,
            &arrivals,
            ReactorEvent::StatusChanged(ReactorStatus::Ready),
            0,
        );
        // The core received a step's result, then the session was lost; the
        // result reaches the thread through its step's future only later.
        dispatch(
            &tx,
            &arrivals,
            ReactorEvent::StatusChanged(ReactorStatus::Disconnected),
            1,
        );
        let steps = delivery.step_actions();
        let late = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(30));
            let step = Actions::parse(&actions()["data"]).unwrap();
            steps
                .sender
                .unbounded_send(StepCompletion {
                    capture_time_us: step.capture_time_us,
                    outcome: StepOutcome::Policy(Ok(PolicyMessage::Actions(step))),
                    counted: true,
                })
                .unwrap();
        });
        wait_until(&seen, 2);
        late.join().unwrap();
        assert_eq!(*seen.lock().unwrap(), ["play 7", "stop"]);
    }

    #[test]
    fn a_result_that_never_comes_holds_the_next_event_only_so_long() {
        let (tx, arrivals, _delivery, seen) = ordered();
        dispatch(
            &tx,
            &arrivals,
            ReactorEvent::StatusChanged(ReactorStatus::Ready),
            0,
        );
        let started = std::time::Instant::now();
        dispatch(
            &tx,
            &arrivals,
            ReactorEvent::StatusChanged(ReactorStatus::Disconnected),
            1,
        );
        wait_until(&seen, 1);
        assert_eq!(*seen.lock().unwrap(), ["stop"]);
        assert!(started.elapsed() >= STEP_RESULT_WAIT);
        // Lined up again: the next event waits for nothing.
        let next = std::time::Instant::now();
        dispatch(
            &tx,
            &arrivals,
            ReactorEvent::StatusChanged(ReactorStatus::Ready),
            1,
        );
        dispatch(
            &tx,
            &arrivals,
            ReactorEvent::StatusChanged(ReactorStatus::Disconnected),
            1,
        );
        wait_until(&seen, 2);
        assert!(next.elapsed() < STEP_RESULT_WAIT);
    }

    fn with(field: &str, value: Value) -> Value {
        let mut message = actions();
        message["data"][field] = value;
        message
    }

    fn parse_actions(message: &Value) -> Result<Actions, ActionsError> {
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
    fn step_output(data: Option<&Value>, error: Option<&str>) -> StepOutput {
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
    fn the_actions_thread_delivers_a_step_result_as_it_does_an_actions_message() {
        let (events, receiver) = mpsc::unbounded();
        let delivery = ActionsDelivery::start(receiver, Weak::new());
        let (sender, delivered) = std::sync::mpsc::channel();
        delivery.set(Arc::new(move |actions| sender.send(actions).unwrap()));
        let pending = delivery.pending().register(1_712_345_678_901);
        // Step results are read while the session is ready, as they only come then.
        events
            .unbounded_send(ReactorEvent::StatusChanged(ReactorStatus::Ready))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));

        let message = actions();
        delivery.step_actions().deliver(
            1_712_345_678_901,
            &step_output(Some(&message["data"]), None),
        );
        let wait = std::time::Duration::from_secs(5);
        let stepped = delivered.recv_timeout(wait).unwrap();
        assert_eq!(stepped, parse_actions(&message).unwrap());
        assert_eq!(delivery.newest_step(), Some(7));
        assert_eq!(pending.result(Some(wait)), Ok(stepped.clone()));

        // A message on the events arrives at the same callback, the same.
        events
            .unbounded_send(ReactorEvent::Message(message))
            .unwrap();
        assert_eq!(delivered.recv_timeout(wait).unwrap(), stepped);

        // Once the core client is gone, the thread ends and a step's result
        // is no longer handed on.
        drop(events);
        let steps = delivery.step_actions();
        let deadline = std::time::Instant::now() + wait;
        while !steps.sender.is_closed() {
            assert!(
                std::time::Instant::now() < deadline,
                "the thread never ended"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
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
