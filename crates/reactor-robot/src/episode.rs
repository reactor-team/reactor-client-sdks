//! Episodes: one attempt at a task, from its start to its end, and the rule
//! that a robot never plays a chunk computed in another episode.
//!
//! A robot policy runs its steps inside episodes. A client starts one with
//! `start_episode`, which may name the task, a seed and metadata, and ends it
//! with `end_episode`, which says how the attempt turned out. The model
//! announces each boundary to every client, and numbers its episodes from 1
//! in the session:
//!
//! ```text
//! {"type": "start_episode",   "data": {"task": "pick the cube", "seed": 7}}
//! {"type": "episode_started", "data": {"episode_id": 2, "task": "pick the cube",
//!                                      "seed": 7, "metadata": {}}}
//! {"type": "end_episode",     "data": {"result": "failure", "detail": "dropped the cube",
//!                                      "episode_id": 2}}
//! {"type": "episode_ended",   "data": {"episode_id": 2, "result": "failure",
//!                                      "reason": "end_episode", "detail": "dropped the cube",
//!                                      "steps": 41, "duration_ms": 2050.4}}
//! ```
//!
//! Every `actions` message names the episode its step ran in. A chunk that
//! was computed in one episode and arrives once another has started, or once
//! its own has ended, would move the robot for an attempt that is over:
//! [`EpisodeTracker`] follows the boundaries and the robot drops such a chunk
//! before it reaches its callback. A chunk that already plays
//! ([`Robot::execute`]) as its episode ends plays on, and stops at the row it
//! reached once another starts.
//!
//! For an evaluation, a robot runs an episode until it ends: by the model
//! (its step limit, a reset), by another client, or by the robot itself once
//! it handed on a number of chunks of it ([`Robot::run_episode`]). It can
//! run a number of them in a row, with a hook before each to set the scene,
//! and gets back how each turned out: its result, its steps and its
//! duration ([`Robot::run_episodes`], [`EpisodeSummary`]).
//!
//! Whoever ends an episode may declare how it turned out ([`EpisodeEnd`]): a
//! robot with [`Robot::end_episode_with`], an operator with
//! [`Operator::end_episode`]. The model records an end that declares nothing
//! as `aborted`. An operator follows the same boundaries
//! ([`Operator::on_episode`]).
//!
//! [`Operator::end_episode`]: crate::Operator::end_episode
//! [`Operator::on_episode`]: crate::Operator::on_episode
//! [`Robot::end_episode_with`]: crate::Robot::end_episode_with
//! [`Robot::execute`]: crate::Robot::execute
//! [`Robot::run_episode`]: crate::Robot::run_episode
//! [`Robot::run_episodes`]: crate::Robot::run_episodes

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot;
use futures::future::{self, BoxFuture, Either};
use futures::StreamExt;
use reactor_core::events::ReactorEvent;
use reactor_core::reactor::Reactor;
use reactor_core::state::ReactorStatus;
use serde_json::{Map, Value};

use crate::actions::as_integer;
use crate::join_role::{send_allowed, CommandError, Joined};

/// Runs a future on the host's executor, in the background.
///
/// The robot has no executor of its own: what it must do after the call that
/// asked for it returned, such as ending an episode a dropped run left
/// running, goes to the host through this.
pub type Spawner = Arc<dyn Fn(BoxFuture<'static, ()>) + Send + Sync>;

/// The command that starts an episode.
pub const START_EPISODE: &str = "start_episode";

/// The command that ends the running episode.
pub const END_EPISODE: &str = "end_episode";

/// The message the model announces an episode's start with.
pub const EPISODE_STARTED: &str = "episode_started";

/// The message the model announces an episode's end with.
pub const EPISODE_ENDED: &str = "episode_ended";

/// The code the model refuses `end_episode` with while no episode runs.
pub const NO_EPISODE: &str = "no_episode";

/// How long the robot waits, once the model accepted `start_episode` or
/// `end_episode`, for the boundary it announces. The model sends it before
/// its reply, so this only bounds a model that never does.
pub const EPISODE_ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(2);

/// What a new episode is asked to be: the fields of `start_episode`, each
/// left out when `None`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EpisodeStart {
    /// The task the policy is asked to perform, the `task` of every
    /// observation in the episode.
    pub task: Option<String>,
    /// A seed for the episode, which the model keeps with it.
    pub seed: Option<i64>,
    /// Anything else to keep with the episode.
    pub metadata: Option<Map<String, Value>>,
}

impl EpisodeStart {
    /// An episode with nothing asked of it.
    pub fn new() -> Self {
        Self::default()
    }

    /// With `task`.
    pub fn with_task(mut self, task: impl Into<String>) -> Self {
        self.task = Some(task.into());
        self
    }

    /// With `seed`.
    pub fn with_seed(mut self, seed: i64) -> Self {
        self.seed = Some(seed);
        self
    }

    /// With `metadata`.
    pub fn with_metadata(mut self, metadata: Map<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// The `data` of `start_episode`: only the fields that are set, so a model
    /// that declares none of them accepts an episode that sets none.
    pub fn data(&self) -> Value {
        let mut data = Map::new();
        if let Some(task) = &self.task {
            data.insert("task".into(), Value::from(task.clone()));
        }
        if let Some(seed) = self.seed {
            data.insert("seed".into(), Value::from(seed));
        }
        if let Some(metadata) = &self.metadata {
            data.insert("metadata".into(), Value::Object(metadata.clone()));
        }
        Value::Object(data)
    }
}

/// An episode the model started, as `episode_started` announced it.
#[derive(Debug, Clone, PartialEq)]
pub struct Episode {
    /// The episode, numbered from 1 in the session; every `actions` of it
    /// carries this as its [`episode_id`](crate::Actions::episode_id).
    pub id: u64,
    /// The task it was started with, if any.
    pub task: Option<String>,
    /// The seed it was started with, if any.
    pub seed: Option<i64>,
    /// The metadata it was started with; empty when none.
    pub metadata: Map<String, Value>,
}

/// An episode that ended, as `episode_ended` announced it.
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeEnded {
    /// The episode that ended.
    pub id: u64,
    /// How it turned out: `success`, `failure` or `aborted`, as
    /// `end_episode` declared it or the model decided, or whatever else the
    /// model says.
    pub result: String,
    /// What ended it, unless it succeeded: `end_episode`, `reset`,
    /// `robot_left`, `session_ended`, `max_episode_steps`, or whatever else
    /// the model says; `None` on success.
    pub reason: Option<String>,
    /// The free text `end_episode` gave with the result; `None` when it gave
    /// none.
    pub detail: Option<String>,
    /// How many steps the policy ran in it.
    pub steps: u64,
    /// Milliseconds from its start to its end, on the runtime's clock.
    pub duration_ms: f64,
}

/// How an episode turned out, as `end_episode` declares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeResult {
    /// The attempt succeeded.
    Success,
    /// The attempt failed.
    Failure,
    /// The attempt was given up; what the model records when no result is
    /// declared.
    Aborted,
}

impl EpisodeResult {
    /// The result as the wire names it.
    pub fn as_str(self) -> &'static str {
        match self {
            EpisodeResult::Success => "success",
            EpisodeResult::Failure => "failure",
            EpisodeResult::Aborted => "aborted",
        }
    }

    /// The result the wire names `name`, if it is one.
    pub fn parse(name: &str) -> Option<EpisodeResult> {
        match name {
            "success" => Some(EpisodeResult::Success),
            "failure" => Some(EpisodeResult::Failure),
            "aborted" => Some(EpisodeResult::Aborted),
            _ => None,
        }
    }
}

/// How an episode is ended: the fields of `end_episode`, each left out when
/// `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpisodeEnd {
    /// How it turned out; the model records `aborted` when `None`.
    pub result: Option<EpisodeResult>,
    /// Free text about the result, for a person to read.
    pub detail: Option<String>,
    /// The episode to end: the model ends it only if it is the one running,
    /// and refuses with `no_episode` otherwise. `None` ends whichever runs.
    pub episode_id: Option<u64>,
}

impl EpisodeEnd {
    /// An end that declares nothing: the model records it as `aborted`.
    pub fn new() -> Self {
        Self::default()
    }

    /// With `result`.
    pub fn with_result(mut self, result: EpisodeResult) -> Self {
        self.result = Some(result);
        self
    }

    /// With `detail`.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Ending episode `id` only, never another one that started since.
    pub fn with_episode(mut self, id: u64) -> Self {
        self.episode_id = Some(id);
        self
    }

    /// The `data` of `end_episode`: only the fields that are set.
    pub fn data(&self) -> Value {
        let mut data = Map::new();
        if let Some(result) = self.result {
            data.insert("result".into(), Value::from(result.as_str()));
        }
        if let Some(detail) = &self.detail {
            data.insert("detail".into(), Value::from(detail.clone()));
        }
        if let Some(id) = self.episode_id {
            data.insert("episode_id".into(), Value::from(id));
        }
        Value::Object(data)
    }
}

/// A boundary of an episode, as the model announces it.
#[derive(Debug, Clone, PartialEq)]
pub enum EpisodeMessage {
    /// An episode started.
    Started(Episode),
    /// An episode ended.
    Ended(EpisodeEnded),
}

/// Why an episode was not started or ended.
#[derive(Debug, thiserror::Error)]
pub enum EpisodeError {
    /// The command was not sent, or the model refused it: before the robot
    /// joined, when its role may not send it, while an episode already runs
    /// (`episode_running`), or for a field the model cannot take
    /// (`invalid_episode`).
    #[error(transparent)]
    Command(#[from] CommandError),
    /// The model accepted the command but gave no boundary: `start_episode`
    /// answered with no `episode_started`, or `end_episode` with no
    /// `episode_ended` announced within [`EPISODE_ANNOUNCE_TIMEOUT`].
    #[error("{command} was accepted, but the model announced no {expected}")]
    NotAnnounced {
        /// The command sent.
        command: &'static str,
        /// The message the model should have sent.
        expected: &'static str,
    },
    /// The model announced the boundary with a message this SDK cannot read.
    #[error("{message} is malformed: {why}")]
    Malformed {
        /// The message type.
        message: &'static str,
        /// What is wrong with it.
        why: String,
    },
    /// Episode `id` is not one the robot can run: it neither runs nor is the
    /// newest that ended, as far as the robot heard.
    #[error("episode {id} is not running")]
    NotRunning {
        /// The episode asked for.
        id: u64,
    },
    /// The robot lost its session while it ran episode `id`.
    #[error("the robot disconnected while episode {id} ran")]
    Disconnected {
        /// The episode that ran.
        id: u64,
    },
}

/// Why [`Robot::run_episodes`](crate::Robot::run_episodes) stopped before it
/// ran every episode, with the episodes that finished before it stopped.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct RunEpisodesStopped<E> {
    /// What stopped the run: the first error, or a cancel.
    pub error: RunEpisodesError<E>,
    /// How each episode that finished before the run stopped turned out, in
    /// order.
    pub finished: Vec<EpisodeSummary>,
    /// The episode in progress that the run ended as aborted when it
    /// stopped; `None` when none was in progress, it had already ended, or
    /// ending it failed.
    pub aborted: Option<u64>,
}

/// What stopped [`Robot::run_episodes`](crate::Robot::run_episodes): the
/// first error, after which no episode runs, or a cancel.
#[derive(Debug, thiserror::Error)]
pub enum RunEpisodesError<E> {
    /// The run was cancelled with its [`CancelToken`](crate::CancelToken).
    #[error("the run of episodes was cancelled")]
    Cancelled,
    /// `before_each` failed for episode `index`, which never started.
    #[error("before_each({index}) failed: {error}")]
    BeforeEach {
        /// The episode it was called for, from 0.
        index: usize,
        /// What it failed with.
        error: E,
    },
    /// Starting or running an episode failed, as
    /// [`Robot::start_episode`](crate::Robot::start_episode) or
    /// [`Robot::run_episode`](crate::Robot::run_episode) fails.
    #[error(transparent)]
    Episode(#[from] EpisodeError),
}

/// How an episode a robot ran turned out: one per episode of
/// [`Robot::run_episodes`](crate::Robot::run_episodes).
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeSummary {
    /// The episode, as the model announced its start.
    pub episode: Episode,
    /// How it ended, as the model announced it in `episode_ended`.
    pub result: String,
    /// How many steps the policy ran in it, as the model counted them. May
    /// exceed the `max_steps` the robot ran it for by the steps already on
    /// their way when the robot ended it.
    pub steps: u64,
    /// Milliseconds from its start to its end, on the runtime's clock.
    pub duration_ms: f64,
    /// Whether this run ended it, on handing on its `max_steps`-th chunk,
    /// rather than the model, another client or another run of the same
    /// episode. Of several runs of one episode, only the one that sent
    /// `end_episode` says so, and only when that command ended it.
    pub reached_max_steps: bool,
}

impl EpisodeSummary {
    fn new(episode: Episode, ended: EpisodeEnded, reached_max_steps: bool) -> Self {
        Self {
            episode,
            result: ended.result,
            steps: ended.steps,
            duration_ms: ended.duration_ms,
            reached_max_steps,
        }
    }
}

impl EpisodeMessage {
    /// Parses a model message, `{"type": ..., "data": {...}}`.
    ///
    /// Returns `None` for a message of another type.
    ///
    /// # Errors
    ///
    /// [`EpisodeError::Malformed`] for an `episode_started` or `episode_ended`
    /// whose `episode_id` is not an integer of 1 or more, or whose other
    /// fields have the wrong type.
    pub fn parse(message: &Value) -> Option<Result<EpisodeMessage, EpisodeError>> {
        let data = message.get("data").unwrap_or(&Value::Null);
        match message.get("type").and_then(Value::as_str)? {
            EPISODE_STARTED => Some(parse_started(data).map(EpisodeMessage::Started)),
            EPISODE_ENDED => Some(parse_ended(data).map(EpisodeMessage::Ended)),
            _ => None,
        }
    }

    /// The episode the boundary belongs to.
    pub fn id(&self) -> u64 {
        match self {
            EpisodeMessage::Started(episode) => episode.id,
            EpisodeMessage::Ended(ended) => ended.id,
        }
    }
}

fn malformed(message: &'static str, why: impl Into<String>) -> EpisodeError {
    EpisodeError::Malformed {
        message,
        why: why.into(),
    }
}

fn object<'a>(
    message: &'static str,
    data: &'a Value,
) -> Result<&'a Map<String, Value>, EpisodeError> {
    data.as_object()
        .ok_or_else(|| malformed(message, "data is not an object"))
}

fn episode_id(message: &'static str, data: &Map<String, Value>) -> Result<u64, EpisodeError> {
    data.get("episode_id")
        .and_then(as_integer)
        .and_then(|id| u64::try_from(id).ok())
        .filter(|id| *id >= 1)
        .ok_or_else(|| malformed(message, "episode_id must be an integer of 1 or more"))
}

/// A field that is absent or null as `None`, else what `read` makes of it.
fn optional<T>(
    message: &'static str,
    data: &Map<String, Value>,
    field: &str,
    expected: &str,
    read: impl Fn(&Value) -> Option<T>,
) -> Result<Option<T>, EpisodeError> {
    match data.get(field).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => read(value)
            .map(Some)
            .ok_or_else(|| malformed(message, format!("{field} must be {expected}, got {value}"))),
    }
}

/// `value`, or why the field is malformed.
fn required<T>(
    message: &'static str,
    field: &str,
    expected: &str,
    value: Option<T>,
) -> Result<T, EpisodeError> {
    value.ok_or_else(|| malformed(message, format!("{field} must be {expected}")))
}

fn parse_started(data: &Value) -> Result<Episode, EpisodeError> {
    let message = EPISODE_STARTED;
    let data = object(message, data)?;
    Ok(Episode {
        id: episode_id(message, data)?,
        task: optional(message, data, "task", "a string", |v| {
            v.as_str().map(str::to_owned)
        })?,
        seed: optional(message, data, "seed", "an integer", as_integer)?,
        metadata: optional(message, data, "metadata", "an object", |v| {
            v.as_object().cloned()
        })?
        .unwrap_or_default(),
    })
}

fn parse_ended(data: &Value) -> Result<EpisodeEnded, EpisodeError> {
    let message = EPISODE_ENDED;
    let data = object(message, data)?;
    Ok(EpisodeEnded {
        id: episode_id(message, data)?,
        result: required(
            message,
            "result",
            "a string",
            data.get("result")
                .and_then(Value::as_str)
                .map(str::to_owned),
        )?,
        reason: optional(message, data, "reason", "a string", |v| {
            v.as_str().map(str::to_owned)
        })?,
        detail: optional(message, data, "detail", "a string", |v| {
            v.as_str().map(str::to_owned)
        })?,
        steps: required(
            message,
            "steps",
            "an integer of zero or more",
            data.get("steps")
                .and_then(as_integer)
                .and_then(|n| u64::try_from(n).ok()),
        )?,
        duration_ms: required(
            message,
            "duration_ms",
            "a number",
            data.get("duration_ms").and_then(Value::as_f64),
        )?,
    })
}

/// Where the session stands in its episodes, as far as the robot has heard.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EpisodeState {
    /// No boundary heard since the robot connected: a model without episodes,
    /// or one whose episode started before the robot heard it.
    #[default]
    Unknown,
    /// The episode with this id is running.
    Running(u64),
    /// The episode with this id ended, and no other has started since.
    Ended(u64),
}

/// Follows the boundaries the model announces, and tells which chunks the
/// robot may still play.
///
/// Boundaries only move it forward: one of an episode older than the newest
/// heard is ignored. So the robot may tell it of a boundary as soon as it
/// learns of one, ahead of the thread that reads them in order, and that
/// thread catching up later changes nothing.
///
/// It also counts the chunks of the running episode the robot handed on,
/// keeps the newest episode that started and how the newest one ended, and
/// wakes those [`watch`](Self::watch)ing it on every change, so a robot can
/// wait for an episode to reach a number of steps or to end.
#[derive(Debug, Default)]
pub struct EpisodeTracker {
    inner: Mutex<Tracked>,
}

#[derive(Debug, Default)]
struct Tracked {
    state: EpisodeState,
    /// The newest episode heard to start.
    started: Option<Episode>,
    /// How the newest episode heard to end ended.
    ended: Option<EpisodeEnded>,
    /// Chunks of the running episode handed on.
    steps: u64,
    /// The episode a run claimed the close of at its step limit.
    limit_close: Option<u64>,
    /// The newest episode whose start, and the newest whose end, was handed
    /// to a callback: a client that starts an episode hears its
    /// `episode_started` twice, as the reply and as the announcement.
    handed: (u64, u64),
    watchers: Vec<UnboundedSender<()>>,
}

impl Tracked {
    fn wake(&mut self) {
        self.watchers.retain(|tx| tx.unbounded_send(()).is_ok());
    }
}

impl EpisodeTracker {
    /// Where the session stands.
    pub fn state(&self) -> EpisodeState {
        self.inner.lock().unwrap().state
    }

    /// How many chunks of episode `id` the robot handed on, while it runs;
    /// `None` when it does not.
    pub fn steps(&self, id: u64) -> Option<u64> {
        let inner = self.inner.lock().unwrap();
        (inner.state == EpisodeState::Running(id)).then_some(inner.steps)
    }

    /// Episode `id` as `episode_started` announced it, if it is the newest
    /// heard to start.
    pub fn episode(&self, id: u64) -> Option<Episode> {
        let inner = self.inner.lock().unwrap();
        inner.started.clone().filter(|episode| episode.id == id)
    }

    /// How episode `id` ended, if it is the newest heard to end.
    pub fn ended(&self, id: u64) -> Option<EpisodeEnded> {
        let inner = self.inner.lock().unwrap();
        inner.ended.clone().filter(|ended| ended.id == id)
    }

    /// A channel that gets a `()` on every change: a boundary, a chunk
    /// counted, a reset. Dropping it stops them.
    pub fn watch(&self) -> UnboundedReceiver<()> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        self.inner.lock().unwrap().watchers.push(tx);
        rx
    }

    /// Counts a chunk of episode `episode_id` the robot handed on, if that
    /// episode runs.
    pub fn count_step(&self, episode_id: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner.state == EpisodeState::Running(episode_id) {
            inner.steps += 1;
            inner.wake();
        }
    }

    /// Claims, for one run, the close of episode `id` at its step limit: true
    /// for the first claim while `id` runs, false for every other one, so
    /// only one run sends `end_episode` for it.
    pub fn claim_limit_close(&self, id: u64) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.state != EpisodeState::Running(id) || inner.limit_close == Some(id) {
            return false;
        }
        inner.limit_close = Some(id);
        true
    }

    /// The episode running, if the robot heard it start and not end.
    pub fn running(&self) -> Option<u64> {
        match self.state() {
            EpisodeState::Running(id) => Some(id),
            _ => None,
        }
    }

    /// Takes in a boundary.
    pub fn observe(&self, boundary: &EpisodeMessage) {
        let mut inner = self.inner.lock().unwrap();
        let newest = match inner.state {
            EpisodeState::Unknown => 0,
            EpisodeState::Running(id) | EpisodeState::Ended(id) => id,
        };
        let id = boundary.id();
        match boundary {
            EpisodeMessage::Started(episode) if id > newest => {
                inner.state = EpisodeState::Running(id);
                inner.started = Some(episode.clone());
                inner.steps = 0;
            }
            EpisodeMessage::Ended(ended) if id >= newest => {
                inner.state = EpisodeState::Ended(id);
                inner.ended = Some(ended.clone());
            }
            _ => return,
        }
        inner.wake();
    }

    /// Forgets every boundary, for a new session.
    pub fn reset(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.state = EpisodeState::Unknown;
        inner.started = None;
        inner.ended = None;
        inner.steps = 0;
        inner.limit_close = None;
        inner.handed = (0, 0);
        inner.wake();
    }

    /// Whether `boundary` was not handed to a callback yet, noting it as
    /// handed: each start and each end is handed once, however many times it
    /// is heard.
    pub fn first_heard(&self, boundary: &EpisodeMessage) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let newest = match boundary {
            EpisodeMessage::Started(_) => &mut inner.handed.0,
            EpisodeMessage::Ended(_) => &mut inner.handed.1,
        };
        if boundary.id() <= *newest {
            return false;
        }
        *newest = boundary.id();
        true
    }

    /// Whether the robot may play a chunk computed in `episode_id`.
    ///
    /// Always, from a model that runs no episodes (`None`) and before the
    /// robot heard any boundary. Otherwise only while that very episode runs:
    /// never one of an episode that ended, nor of one before the running one.
    pub fn admits(&self, episode_id: Option<u64>) -> bool {
        let Some(id) = episode_id else {
            return true;
        };
        match self.state() {
            EpisodeState::Unknown => true,
            EpisodeState::Running(running) => running == id,
            EpisodeState::Ended(_) => false,
        }
    }

    /// Whether another episode started since the one of `episode_id`, so a
    /// chunk of it that already plays must stop. Never for a model that runs
    /// no episodes (`None`).
    pub fn overtaken(&self, episode_id: Option<u64>) -> bool {
        match (self.state(), episode_id) {
            (EpisodeState::Running(newest) | EpisodeState::Ended(newest), Some(id)) => newest != id,
            _ => false,
        }
    }
}

/// Sends `start_episode` with `start`, and returns the episode the model
/// answered it with, telling `tracker`.
///
/// The model answers the command with the `episode_started` of the episode it
/// started, besides announcing it to every client, so the episode returned is
/// this command's own, never one another client started at the same time.
pub(crate) async fn start(
    reactor: &Reactor,
    joined: Option<Joined>,
    tracker: &EpisodeTracker,
    start: &EpisodeStart,
) -> Result<Episode, EpisodeError> {
    let reply = send_allowed(reactor, joined, START_EPISODE, start.data()).await?;
    match reply.as_ref().and_then(EpisodeMessage::parse) {
        Some(Ok(EpisodeMessage::Started(episode))) => {
            tracker.observe(&EpisodeMessage::Started(episode.clone()));
            Ok(episode)
        }
        Some(Err(error)) => Err(error),
        Some(Ok(EpisodeMessage::Ended(_))) | None => Err(EpisodeError::NotAnnounced {
            command: START_EPISODE,
            expected: EPISODE_STARTED,
        }),
    }
}

/// Ends episode `id` with `end_episode`, declaring what `end` does of how it
/// turned out, if it still runs, and returns how the model announced its end.
///
/// `Ok(None)` when it no longer runs, as far as `tracker` or the model know:
/// it already ended, by the policy's step limit, another client, or a reset.
/// Nothing is sent then, and `end_episode` names episode `id`, so another
/// episode a client started since is never ended in its place. The ending
/// returned is the one announced for episode `id`, never another episode's
/// that other clients caused meanwhile.
///
/// The command names episode `id`, so the model refuses it, rather than end
/// another episode, when a client ended `id` and started the next between
/// the check here and the command reaching it.
pub(crate) async fn end(
    reactor: &Reactor,
    joined: Option<Joined>,
    tracker: &EpisodeTracker,
    id: u64,
    end: EpisodeEnd,
) -> Result<Option<EpisodeEnded>, EpisodeError> {
    if !matches!(tracker.state(), EpisodeState::Running(running) if running == id) {
        return Ok(None);
    }
    let data = end.with_episode(id).data();
    end_running(reactor, joined, tracker, data, Some(id)).await
}

/// Sends `end_episode` with `data`, and returns how the model announced the
/// end, telling `tracker`: the end of episode `id` when it is given, or else
/// the first end announced, for `data` that ends whichever episode runs.
///
/// `Ok(None)` when the model refused it because no episode runs.
pub(crate) async fn end_running(
    reactor: &Reactor,
    joined: Option<Joined>,
    tracker: &EpisodeTracker,
    data: Value,
    id: Option<u64>,
) -> Result<Option<EpisodeEnded>, EpisodeError> {
    let mut events = reactor.subscribe();
    match send_allowed(reactor, joined, END_EPISODE, data).await {
        Ok(_) => {}
        Err(CommandError::Core(reactor_core::error::CoreError::CommandRequest {
            code, ..
        })) if code == NO_EPISODE => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    match announced(&mut events, EPISODE_ENDED, id).await {
        Some(Ok(EpisodeMessage::Ended(ended))) => {
            tracker.observe(&EpisodeMessage::Ended(ended.clone()));
            Ok(Some(ended))
        }
        Some(Ok(EpisodeMessage::Started(_))) => unreachable!("announced() filters by type"),
        Some(Err(error)) => Err(error),
        None => Err(EpisodeError::NotAnnounced {
            command: END_EPISODE,
            expected: EPISODE_ENDED,
        }),
    }
}

/// Runs episode `id` until it ends, and returns how it turned out.
///
/// The episode ends by the model or another client, or by the robot once it
/// handed on `max_steps` chunks of it: then it is ended with `end_episode`,
/// not as aborted, by the first run of the episode to reach its limit only;
/// the others wait for the end like any other. With no `max_steps` only the
/// model or another client ends it. An episode that already ended, if it is
/// the newest that did, returns at once.
///
/// The run that takes the close on itself keeps it: when it is dropped while
/// its `end_episode` is in flight, or the command fails, and the episode still
/// runs, `spawner` runs one more `end_episode` in the background ([`EndOnDrop`]).
pub(crate) async fn run(
    reactor: &Arc<Reactor>,
    joined: Option<Joined>,
    tracker: &Arc<EpisodeTracker>,
    id: u64,
    max_steps: Option<u64>,
    spawner: Option<Spawner>,
) -> Result<EpisodeSummary, EpisodeError> {
    // Both subscribed before the first check, so no change between a check
    // and the wait that follows it is missed.
    let mut changes = tracker.watch();
    let mut events = reactor.subscribe();
    let Some(episode) = tracker.episode(id) else {
        return Err(EpisodeError::NotRunning { id });
    };
    let mut reached = false;
    loop {
        if let Some(ended) = tracker.ended(id) {
            // Ended by the model, another client or another run.
            return Ok(EpisodeSummary::new(episode, ended, false));
        }
        let Some(steps) = tracker.steps(id) else {
            // It may have ended between the two reads.
            return match tracker.ended(id) {
                Some(ended) => Ok(EpisodeSummary::new(episode, ended, false)),
                None => Err(EpisodeError::NotRunning { id }),
            };
        };
        if !reached && max_steps.is_some_and(|max| steps >= max) {
            reached = true;
            if tracker.claim_limit_close(id) {
                let mut close = EndOnDrop {
                    reactor: Arc::clone(reactor),
                    joined: joined.clone(),
                    tracker: Arc::clone(tracker),
                    id,
                    spawner: spawner.clone(),
                    armed: true,
                };
                let outcome = end(reactor, joined.clone(), tracker, id, EpisodeEnd::new()).await;
                if outcome.is_ok() {
                    // Ended, by this run or by someone else meanwhile.
                    close.armed = false;
                }
                if let Some(ended) = outcome? {
                    return Ok(EpisodeSummary::new(episode, ended, true));
                }
            }
            // Another run closes it, or it ended meanwhile by someone else:
            // the tracker hears how.
            continue;
        }
        if reactor.status() != ReactorStatus::Ready {
            return Err(EpisodeError::Disconnected { id });
        }
        match future::select(changes.next(), events.next()).await {
            Either::Right((Some(ReactorEvent::Message(message)), _)) => {
                // A boundary the tracker cannot read never ends the episode
                // for it, so the run would wait forever.
                if let Some(Err(error)) = EpisodeMessage::parse(&message) {
                    return Err(error);
                }
            }
            Either::Left((Some(()), _)) | Either::Right((Some(_), _)) => {}
            Either::Left((None, _)) | Either::Right((None, _)) => {
                return Err(EpisodeError::Disconnected { id });
            }
        }
    }
}

/// The close of an episode a run took on itself at its `max_steps`, kept until
/// it is done.
///
/// Dropped while armed, as when the run's future is dropped with its
/// `end_episode` in flight or the command failed, and with the episode still
/// running, it has [`Spawner`] run one more `end_episode` in the background,
/// and logs how that went. The attempt is bounded as any `end_episode` is: by
/// the core's command timeout and by [`EPISODE_ANNOUNCE_TIMEOUT`]. With no
/// spawner it logs that the episode was left running.
struct EndOnDrop {
    reactor: Arc<Reactor>,
    joined: Option<Joined>,
    tracker: Arc<EpisodeTracker>,
    id: u64,
    spawner: Option<Spawner>,
    armed: bool,
}

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        let id = self.id;
        if !self.armed || self.tracker.running() != Some(id) {
            return;
        }
        let Some(spawn) = self.spawner.as_ref() else {
            log::warn!(
                "episode {id} reached its max_steps, but its end_episode did not complete \
                 and no spawner is set: it is left running"
            );
            return;
        };
        let reactor = Arc::clone(&self.reactor);
        let tracker = Arc::clone(&self.tracker);
        let joined = self.joined.clone();
        spawn(Box::pin(async move {
            match end(&reactor, joined, &tracker, id, EpisodeEnd::new()).await {
                Ok(_) => log::info!("ended episode {id}, which its run left running"),
                Err(error) => log::warn!("could not end episode {id} after its run: {error}"),
            }
        }));
    }
}

/// The newest `kind` boundary on `events`, of episode `id` when it is given:
/// those already waiting, or else the first to arrive within
/// [`EPISODE_ANNOUNCE_TIMEOUT`]. `None` when none did. A malformed boundary
/// is returned as its error whatever episode it names.
async fn announced(
    events: &mut UnboundedReceiver<ReactorEvent>,
    kind: &'static str,
    id: Option<u64>,
) -> Option<Result<EpisodeMessage, EpisodeError>> {
    let of_kind = |event: ReactorEvent| match event {
        ReactorEvent::Message(message)
            if message.get("type").and_then(Value::as_str) == Some(kind) =>
        {
            EpisodeMessage::parse(&message).filter(|boundary| match (boundary, id) {
                (Ok(boundary), Some(id)) => boundary.id() == id,
                _ => true,
            })
        }
        _ => None,
    };
    let mut newest = None;
    while let Ok(event) = events.try_recv() {
        if let Some(boundary) = of_kind(event) {
            newest = Some(boundary);
        }
    }
    if newest.is_some() {
        return newest;
    }
    let mut timeout = timeout(EPISODE_ANNOUNCE_TIMEOUT);
    loop {
        match future::select(events.next(), timeout).await {
            Either::Left((Some(event), pending)) => {
                if let Some(boundary) = of_kind(event) {
                    return Some(boundary);
                }
                timeout = pending;
            }
            Either::Left((None, _)) | Either::Right(_) => return None,
        }
    }
}

/// A future that resolves after `duration`, on a thread of its own, so the
/// robot needs no async runtime of its own to wait.
fn timeout(duration: Duration) -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    let _ = thread::Builder::new()
        .name("reactor-robot-episode-timeout".into())
        .spawn(move || {
            thread::sleep(duration);
            let _ = tx.send(());
        });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn started(id: u64) -> EpisodeMessage {
        EpisodeMessage::Started(Episode {
            id,
            task: None,
            seed: None,
            metadata: Map::new(),
        })
    }

    fn ended(id: u64) -> EpisodeMessage {
        EpisodeMessage::Ended(EpisodeEnded {
            id,
            result: "success".into(),
            reason: None,
            detail: None,
            steps: 3,
            duration_ms: 10.0,
        })
    }

    #[test]
    fn start_sends_only_the_fields_that_are_set() {
        assert_eq!(EpisodeStart::new().data(), json!({}));
        let metadata = json!({"operator": "a"}).as_object().unwrap().clone();
        assert_eq!(
            EpisodeStart::new()
                .with_task("pick the cube")
                .with_seed(7)
                .with_metadata(metadata)
                .data(),
            json!({"task": "pick the cube", "seed": 7, "metadata": {"operator": "a"}})
        );
    }

    #[test]
    fn boundaries_parse_with_every_field() {
        let message = json!({"type": "episode_started", "data": {
            "episode_id": 2.0, "task": "pick the cube", "seed": 7, "metadata": {"k": 1},
        }});
        let Some(Ok(EpisodeMessage::Started(episode))) = EpisodeMessage::parse(&message) else {
            panic!("expected episode_started");
        };
        assert_eq!(episode.id, 2);
        assert_eq!(episode.task.as_deref(), Some("pick the cube"));
        assert_eq!(episode.seed, Some(7));
        assert_eq!(episode.metadata["k"], json!(1));

        let message = json!({"type": "episode_started", "data": {
            "episode_id": 1, "task": null, "seed": null, "metadata": {},
        }});
        let Some(Ok(EpisodeMessage::Started(episode))) = EpisodeMessage::parse(&message) else {
            panic!("expected episode_started");
        };
        assert_eq!((episode.task, episode.seed), (None, None));

        let message = json!({"type": "episode_ended", "data": {
            "episode_id": 2, "result": "aborted", "reason": "reset", "detail": null,
            "steps": 41, "duration_ms": 2050.4,
        }});
        assert_eq!(
            EpisodeMessage::parse(&message).unwrap().unwrap(),
            EpisodeMessage::Ended(EpisodeEnded {
                id: 2,
                result: "aborted".into(),
                reason: Some("reset".into()),
                detail: None,
                steps: 41,
                duration_ms: 2050.4,
            })
        );
        assert!(EpisodeMessage::parse(&json!({"type": "actions", "data": {}})).is_none());
    }

    #[test]
    fn a_malformed_boundary_is_refused() {
        for message in [
            json!({"type": "episode_started"}),
            json!({"type": "episode_started", "data": {"episode_id": 0}}),
            json!({"type": "episode_started", "data": {"episode_id": 1.5}}),
            json!({"type": "episode_started", "data": {"episode_id": 1, "task": 3}}),
            json!({"type": "episode_started", "data": {"episode_id": 1, "seed": "7"}}),
            json!({"type": "episode_started", "data": {"episode_id": 1, "metadata": []}}),
            json!({"type": "episode_ended", "data": {"episode_id": 1, "steps": 1,
                "duration_ms": 1.0}}),
            json!({"type": "episode_ended", "data": {"episode_id": 1, "result": "aborted",
                "steps": -1, "duration_ms": 1.0}}),
            json!({"type": "episode_ended", "data": {"episode_id": 1, "result": "aborted",
                "reason": 3, "steps": 1, "duration_ms": 1.0}}),
        ] {
            assert!(
                matches!(
                    EpisodeMessage::parse(&message),
                    Some(Err(EpisodeError::Malformed { .. }))
                ),
                "{message}"
            );
        }
    }

    #[test]
    fn end_sends_only_the_fields_that_are_set() {
        assert_eq!(EpisodeEnd::new().data(), json!({}));
        assert_eq!(
            EpisodeEnd::new()
                .with_result(EpisodeResult::Success)
                .with_detail("cube in the bin")
                .data(),
            json!({"result": "success", "detail": "cube in the bin"})
        );
        for result in [
            EpisodeResult::Success,
            EpisodeResult::Failure,
            EpisodeResult::Aborted,
        ] {
            assert_eq!(EpisodeResult::parse(result.as_str()), Some(result));
        }
        assert_eq!(EpisodeResult::parse("reset"), None);
    }

    #[test]
    fn before_any_boundary_every_chunk_is_admitted() {
        let tracker = EpisodeTracker::default();
        assert!(tracker.admits(None));
        assert!(tracker.admits(Some(3)));
    }

    #[test]
    fn only_chunks_of_the_running_episode_are_admitted() {
        let tracker = EpisodeTracker::default();
        tracker.observe(&started(1));
        assert!(tracker.admits(Some(1)));
        assert!(!tracker.admits(Some(2)));
        assert!(tracker.admits(None));

        tracker.observe(&ended(1));
        assert_eq!(tracker.state(), EpisodeState::Ended(1));
        assert!(!tracker.admits(Some(1)));

        // Its last chunk plays on until another episode starts.
        assert!(!tracker.overtaken(Some(1)));

        tracker.observe(&started(2));
        assert!(!tracker.admits(Some(1)));
        assert!(tracker.admits(Some(2)));
        assert!(tracker.overtaken(Some(1)));
        assert!(!tracker.overtaken(Some(2)));
        assert!(!tracker.overtaken(None));
    }

    #[test]
    fn a_boundary_older_than_the_newest_heard_changes_nothing() {
        let tracker = EpisodeTracker::default();
        // The robot heard episode 2 start first; the reader then catches up
        // on episode 1.
        tracker.observe(&started(2));
        tracker.observe(&started(1));
        tracker.observe(&ended(1));
        assert_eq!(tracker.state(), EpisodeState::Running(2));
        // Hearing the same start twice is harmless too.
        tracker.observe(&started(2));
        assert_eq!(tracker.running(), Some(2));

        tracker.reset();
        assert_eq!(tracker.state(), EpisodeState::Unknown);
    }

    #[test]
    fn steps_are_counted_for_the_running_episode_only_and_watchers_woken() {
        let tracker = EpisodeTracker::default();
        let mut changes = tracker.watch();
        tracker.count_step(1);
        assert_eq!(tracker.steps(1), None, "no episode runs");
        assert!(changes.try_recv().is_err(), "nothing changed");

        tracker.observe(&started(1));
        tracker.count_step(1);
        tracker.count_step(2);
        tracker.count_step(1);
        assert_eq!(tracker.steps(1), Some(2));
        assert_eq!(tracker.episode(1).map(|e| e.id), Some(1));
        assert_eq!(tracker.ended(1), None);
        // The start and two steps counted.
        for _ in 0..3 {
            changes.try_recv().unwrap();
        }
        assert!(changes.try_recv().is_err());

        tracker.observe(&ended(1));
        assert_eq!(tracker.steps(1), None);
        assert_eq!(tracker.ended(1).map(|e| e.steps), Some(3));
        changes.try_recv().unwrap();

        tracker.observe(&started(2));
        assert_eq!(tracker.steps(2), Some(0));
        assert_eq!(tracker.episode(1), None);
        // The newest end is still episode 1's until episode 2 ends.
        assert_eq!(tracker.ended(1).map(|e| e.id), Some(1));

        tracker.reset();
        assert_eq!((tracker.episode(2), tracker.ended(1)), (None, None));
    }
}
