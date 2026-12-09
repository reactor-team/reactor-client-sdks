//! Episodes: one attempt at a task, from its start to its end, and the rule
//! that a robot never plays a chunk computed in another episode.
//!
//! A robot policy runs its steps inside episodes. A client starts one with
//! `start_episode`, which may name the task, a seed and metadata, and ends it
//! with `end_episode`, which says whether the attempt was given up. The model
//! announces each boundary to every client, and numbers its episodes from 1
//! in the session:
//!
//! ```text
//! {"type": "start_episode",   "data": {"task": "pick the cube", "seed": 7}}
//! {"type": "episode_started", "data": {"episode_id": 2, "task": "pick the cube",
//!                                      "seed": 7, "metadata": {}}}
//! {"type": "end_episode",     "data": {"episode_id": 2, "aborted": true}}
//! {"type": "episode_ended",   "data": {"episode_id": 2, "result": "aborted",
//!                                      "steps": 41, "duration_ms": 2050.4}}
//! ```
//!
//! Every `actions` message names the episode its step ran in. A chunk that
//! was computed in one episode and arrives once another has started, or once
//! its own has ended, would move the robot for an attempt that is over:
//! [`EpisodeTracker`] follows the boundaries and the robot drops such a chunk
//! before it reaches its callback.

use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use futures::channel::{mpsc::UnboundedReceiver, oneshot};
use futures::future::{self, Either};
use futures::StreamExt;
use reactor_core::events::ReactorEvent;
use reactor_core::reactor::Reactor;
use serde_json::{Map, Value};

use crate::actions::as_integer;
use crate::join_role::{send_allowed, CommandError, Joined};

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
    /// How it turned out: `success`, `failure` or `aborted`, or whatever
    /// else the model says.
    pub result: String,
    /// How many steps the policy ran in it.
    pub steps: u64,
    /// Milliseconds from its start to its end, on the runtime's clock.
    pub duration_ms: f64,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeState {
    /// No boundary heard since the robot connected: a model without episodes,
    /// or one whose episode started before the robot heard it.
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
#[derive(Debug)]
pub struct EpisodeTracker {
    state: Mutex<EpisodeState>,
}

impl Default for EpisodeTracker {
    fn default() -> Self {
        Self {
            state: Mutex::new(EpisodeState::Unknown),
        }
    }
}

impl EpisodeTracker {
    /// Where the session stands.
    pub fn state(&self) -> EpisodeState {
        *self.state.lock().unwrap()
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
        let mut state = self.state.lock().unwrap();
        let newest = match *state {
            EpisodeState::Unknown => 0,
            EpisodeState::Running(id) | EpisodeState::Ended(id) => id,
        };
        let id = boundary.id();
        *state = match boundary {
            EpisodeMessage::Started(_) if id > newest => EpisodeState::Running(id),
            EpisodeMessage::Ended(_) if id >= newest => EpisodeState::Ended(id),
            _ => return,
        };
    }

    /// Forgets every boundary, for a new session.
    pub fn reset(&self) {
        *self.state.lock().unwrap() = EpisodeState::Unknown;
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

/// Ends episode `id` with `end_episode`, as `aborted` when it was given up,
/// if it still runs, and returns how the model announced its end.
///
/// `Ok(None)` when it no longer runs, as far as `tracker` or the model know:
/// it already ended, by the policy's step limit, another client, or a reset.
/// Nothing is sent then, and `end_episode` names episode `id`, so another
/// episode a client started since is never ended in its place. The ending
/// returned is the one announced for episode `id`, never another episode's
/// that other clients caused meanwhile.
pub(crate) async fn end(
    reactor: &Reactor,
    joined: Option<Joined>,
    tracker: &EpisodeTracker,
    id: u64,
    aborted: bool,
) -> Result<Option<EpisodeEnded>, EpisodeError> {
    if !matches!(tracker.state(), EpisodeState::Running(running) if running == id) {
        return Ok(None);
    }
    let mut events = reactor.subscribe();
    let data = if aborted {
        serde_json::json!({ "episode_id": id, "aborted": true })
    } else {
        serde_json::json!({ "episode_id": id })
    };
    match send_allowed(reactor, joined, END_EPISODE, data).await {
        Ok(_) => {}
        Err(CommandError::Core(reactor_core::error::CoreError::CommandRequest {
            code, ..
        })) if code == NO_EPISODE => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    match announced(&mut events, EPISODE_ENDED, Some(id)).await {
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
            "episode_id": 2, "result": "aborted", "steps": 41, "duration_ms": 2050.4,
        }});
        assert_eq!(
            EpisodeMessage::parse(&message).unwrap().unwrap(),
            EpisodeMessage::Ended(EpisodeEnded {
                id: 2,
                result: "aborted".into(),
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

        tracker.observe(&started(2));
        assert!(!tracker.admits(Some(1)));
        assert!(tracker.admits(Some(2)));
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
}
