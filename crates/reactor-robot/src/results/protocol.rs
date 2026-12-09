//! What a step folder holds, read: a step's `step.json`, its episode's
//! `episode.json`, and the files its `result.json` lists.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::actions::as_integer;
use crate::episode::EpisodeEnded;

use super::{malformed, ResultsError, EPISODE_FILE, RESULT_FILE, STEP_FILE};

/// What one step of the policy did, as its `step.json` says.
#[derive(Debug, Clone, PartialEq)]
pub struct StepRecord {
    /// The policy's step in the session: the `step` of the actions it
    /// computed. Not the step's folder, which the runtime numbers on its own
    /// ([`EpisodeStep::number`]).
    pub step: u64,
    /// The stamp of the capture it observed, on the robot's clock.
    pub capture_time_us: i64,
    /// The episode it ran in.
    pub episode_id: u64,
    /// Its number in the episode.
    pub episode_step: u64,
    /// Whether its chunk reached the clients: not when its episode had ended
    /// by the time it was computed.
    pub sent: bool,
    /// The chunk, row after row; `None` when `generate()` returned no
    /// actions.
    pub chunk: Option<Vec<Vec<f64>>>,
    /// Milliseconds between two consecutive rows.
    pub dt_ms: Option<f64>,
    /// The name of each column; `None` when the policy left them unnamed.
    pub names: Option<Vec<String>>,
    /// What else the policy returned with the chunk.
    pub extra: Option<Map<String, Value>>,
    /// Milliseconds `generate()` took.
    pub generate_ms: f64,
    /// How old the observation was when `generate()` started, in ms.
    pub observation_age_ms: f64,
    /// From the capture to the chunk, in ms, on the robot's clock; `None`
    /// when the robot reported no clock offset.
    pub capture_to_action_ms: Option<f64>,
    /// The task of the observation.
    pub task: Option<String>,
    /// Each camera of the observation, by how far its frame's stamp was
    /// from the capture's, in µs. `None` when the step's input was no
    /// observation.
    pub skew_us: Option<BTreeMap<String, i64>>,
    /// The cameras whose frame was repeated from an earlier capture.
    pub repeated: Vec<String>,
    /// The cameras with no frame in the observation.
    pub missing: Vec<String>,
    /// The file as it was read, with any field this SDK does not know.
    pub raw: Value,
}

fn field<'a>(data: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    data.get(name).filter(|v| !v.is_null())
}

pub(super) fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    value?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect()
}

impl StepRecord {
    /// Reads a `step.json`.
    ///
    /// # Errors
    ///
    /// [`ResultsError::Malformed`] when it is not an object, or a field is
    /// missing or has the wrong type.
    pub fn parse(value: &Value) -> Result<StepRecord, ResultsError> {
        let what = STEP_FILE;
        let data = value
            .as_object()
            .ok_or_else(|| malformed(what, "not an object"))?;
        let integer = |name: &str| {
            field(data, name)
                .and_then(as_integer)
                .ok_or_else(|| malformed(what, format!("{name} must be an integer")))
        };
        let unsigned = |name: &str| {
            integer(name).and_then(|n| {
                u64::try_from(n).map_err(|_| malformed(what, format!("{name} must be 0 or more")))
            })
        };
        let number = |name: &str| {
            field(data, name)
                .and_then(Value::as_f64)
                .ok_or_else(|| malformed(what, format!("{name} must be a number")))
        };
        let chunk = match field(data, "chunk") {
            None => None,
            Some(rows) => Some(
                rows.as_array()
                    .and_then(|rows| {
                        rows.iter()
                            .map(|row| row.as_array()?.iter().map(Value::as_f64).collect())
                            .collect::<Option<Vec<Vec<f64>>>>()
                    })
                    .ok_or_else(|| malformed(what, "chunk must be rows of numbers"))?,
            ),
        };
        let skew_us = match field(data, "skew_us") {
            None => None,
            Some(skew) => Some(
                skew.as_object()
                    .and_then(|skew| {
                        skew.iter()
                            .map(|(camera, us)| Some((camera.clone(), as_integer(us)?)))
                            .collect::<Option<BTreeMap<_, _>>>()
                    })
                    .ok_or_else(|| malformed(what, "skew_us must map cameras to integers"))?,
            ),
        };
        Ok(StepRecord {
            step: unsigned("step")?,
            capture_time_us: integer("capture_time_us")?,
            episode_id: unsigned("episode_id")?,
            episode_step: unsigned("episode_step")?,
            sent: field(data, "sent")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            chunk,
            dt_ms: field(data, "dt_ms").and_then(Value::as_f64),
            names: strings(field(data, "names")),
            extra: field(data, "extra").and_then(Value::as_object).cloned(),
            generate_ms: number("generate_ms")?,
            observation_age_ms: number("observation_age_ms")?,
            capture_to_action_ms: field(data, "capture_to_action_ms").and_then(Value::as_f64),
            task: field(data, "task")
                .and_then(Value::as_str)
                .map(str::to_owned),
            skew_us,
            repeated: strings(field(data, "repeated")).unwrap_or_default(),
            missing: strings(field(data, "missing")).unwrap_or_default(),
            raw: value.clone(),
        })
    }
}

/// An episode as an `episode.json` says, or as a recording keeps it.
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeRecord {
    /// The episode, numbered from 1 in the session.
    pub episode_id: u64,
    /// The task it was started with.
    pub task: Option<String>,
    /// The seed it was started with.
    pub seed: Option<i64>,
    /// The metadata it was started with; empty when none.
    pub metadata: Map<String, Value>,
    /// The steps the policy ran in it, so far.
    pub steps: u64,
    /// Milliseconds since it started, so far, on the runtime's clock.
    pub duration_ms: f64,
    /// How it turned out: `success`, `failure` or `aborted`; `None` while
    /// it runs, and on the last step of one ended between two steps.
    pub outcome: Option<String>,
    /// What ended it, when it ended.
    pub ended_by: Option<String>,
    /// Why, as `end_episode` gave it.
    pub reason: Option<String>,
}

impl EpisodeRecord {
    /// Reads an `episode.json`.
    ///
    /// # Errors
    ///
    /// [`ResultsError::Malformed`] when it is not an object, or
    /// `episode_id`, `steps` or `duration_ms` is missing or of the wrong
    /// type.
    pub fn parse(value: &Value) -> Result<EpisodeRecord, ResultsError> {
        let what = EPISODE_FILE;
        let data = value
            .as_object()
            .ok_or_else(|| malformed(what, "not an object"))?;
        let unsigned = |name: &str| {
            field(data, name)
                .and_then(as_integer)
                .and_then(|n| u64::try_from(n).ok())
                .ok_or_else(|| malformed(what, format!("{name} must be an integer of 0 or more")))
        };
        let text = |name: &str| field(data, name).and_then(Value::as_str).map(str::to_owned);
        Ok(EpisodeRecord {
            episode_id: unsigned("episode_id")?,
            task: text("task"),
            seed: field(data, "seed").and_then(as_integer),
            metadata: field(data, "metadata")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            steps: unsigned("steps")?,
            duration_ms: field(data, "duration_ms")
                .and_then(Value::as_f64)
                .ok_or_else(|| malformed(what, "duration_ms must be a number"))?,
            outcome: text("outcome"),
            ended_by: text("ended_by"),
            reason: text("reason"),
        })
    }

    /// The record as an `episode.json`.
    pub fn to_json(&self) -> Value {
        json!({
            "episode_id": self.episode_id,
            "task": self.task,
            "seed": self.seed,
            "metadata": self.metadata,
            "steps": self.steps,
            "duration_ms": self.duration_ms,
            "outcome": self.outcome,
            "ended_by": self.ended_by,
            "reason": self.reason,
        })
    }

    /// Takes in how the episode ended, as the model announced it, when the
    /// record does not say: an episode ended between two steps keeps no
    /// outcome on its last step.
    pub fn end_with(&mut self, ended: &EpisodeEnded) {
        if ended.id != self.episode_id || self.outcome.is_some() {
            return;
        }
        self.outcome = Some(ended.outcome.clone());
        self.ended_by = ended.ended_by.clone();
        self.reason = ended.reason.clone();
        self.steps = ended.steps;
        self.duration_ms = ended.duration_ms;
    }
}

/// One file a step kept, as its `result.json` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepFileInfo {
    /// The file's name, one path segment.
    pub name: String,
    /// Its media type.
    pub content_type: String,
    /// Its size in bytes.
    pub size: u64,
    /// Where to download it, when the listing gives a URL of its own; else
    /// it is read from the step's route.
    pub url: Option<String>,
}

pub(super) fn parse_files(step: u64, result: &Value) -> Result<Vec<StepFileInfo>, ResultsError> {
    let what = || format!("{RESULT_FILE} of step {step}");
    let Some(files) = result.get("files").filter(|f| !f.is_null()) else {
        return Ok(Vec::new());
    };
    files
        .as_array()
        .ok_or_else(|| malformed(what(), "files must be a list"))?
        .iter()
        .map(|file| {
            let name = file
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty() && !name.contains(['/', '\\']) && *name != "..")
                .ok_or_else(|| malformed(what(), "a file has no name, or one with a path"))?;
            Ok(StepFileInfo {
                name: name.to_owned(),
                content_type: file
                    .get("content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream")
                    .to_owned(),
                size: file.get("size").and_then(Value::as_u64).unwrap_or(0),
                url: file.get("url").and_then(Value::as_str).map(str::to_owned),
            })
        })
        .collect()
}

/// One step of an episode: what it did, and the files it kept.
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeStep {
    /// The step's folder in the session's step results, counted from 1: the
    /// number the step routes, and a recording's `steps/`, know it by.
    pub number: u64,
    /// Its `step.json`.
    pub record: StepRecord,
    /// Every file its folder holds besides `result.json`.
    pub files: Vec<StepFileInfo>,
}

impl EpisodeStep {
    /// Whether the step kept the file `name`.
    pub fn has(&self, name: &str) -> bool {
        self.files.iter().any(|f| f.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step_json() -> Value {
        json!({
            "step": 7, "capture_time_us": 1_712_345_678_901_i64, "episode_id": 2,
            "episode_step": 3, "sent": true, "chunk": [[0.1, 0.2]], "dt_ms": 20.0,
            "names": ["j0", "j1"], "extra": {}, "generate_ms": 41.3,
            "observation_age_ms": 44.0, "capture_to_action_ms": 47.9,
            "task": null, "skew_us": {"scene": 0}, "repeated": [], "missing": [],
        })
    }

    #[test]
    fn a_step_json_is_read_with_every_field() {
        let record = StepRecord::parse(&step_json()).unwrap();
        assert_eq!(record.step, 7);
        assert_eq!(record.capture_time_us, 1_712_345_678_901);
        assert_eq!((record.episode_id, record.episode_step), (2, 3));
        assert!(record.sent);
        assert_eq!(record.chunk, Some(vec![vec![0.1, 0.2]]));
        assert_eq!(
            record.names.as_deref(),
            Some(&["j0".into(), "j1".into()][..])
        );
        assert_eq!(record.capture_to_action_ms, Some(47.9));
        assert_eq!(record.skew_us.unwrap()["scene"], 0);
        assert!(record.task.is_none());
    }

    #[test]
    fn a_step_without_actions_has_no_chunk() {
        let mut value = step_json();
        for key in ["chunk", "dt_ms", "names", "extra", "capture_to_action_ms"] {
            value[key] = Value::Null;
        }
        let record = StepRecord::parse(&value).unwrap();
        assert!(record.chunk.is_none() && record.dt_ms.is_none() && record.names.is_none());
    }

    #[test]
    fn a_malformed_step_json_is_refused() {
        for (key, bad) in [
            ("step", json!("7")),
            ("episode_id", json!(-1)),
            ("chunk", json!([["a"]])),
            ("skew_us", json!({"scene": "x"})),
            ("generate_ms", Value::Null),
        ] {
            let mut value = step_json();
            value[key] = bad;
            assert!(
                matches!(
                    StepRecord::parse(&value),
                    Err(ResultsError::Malformed { .. })
                ),
                "{key}"
            );
        }
    }

    #[test]
    fn an_episode_ended_between_steps_takes_its_end_from_the_announcement() {
        let mut record = EpisodeRecord::parse(&json!({
            "episode_id": 2, "task": "pick", "seed": 7, "metadata": {"k": 1},
            "steps": 4, "duration_ms": 150.2, "outcome": null,
            "ended_by": null, "reason": null,
        }))
        .unwrap();
        let ended = EpisodeEnded {
            id: 2,
            outcome: "success".into(),
            ended_by: Some("end_episode".into()),
            reason: Some("in the bin".into()),
            steps: 5,
            duration_ms: 180.0,
        };
        record.end_with(&EpisodeEnded {
            id: 3,
            ..ended.clone()
        });
        assert!(
            record.outcome.is_none(),
            "another episode's end changes nothing"
        );
        record.end_with(&ended);
        assert_eq!(record.outcome.as_deref(), Some("success"));
        assert_eq!((record.steps, record.duration_ms), (5, 180.0));
        assert_eq!(EpisodeRecord::parse(&record.to_json()).unwrap(), record);
    }

    #[test]
    fn a_listing_with_a_path_for_a_name_is_refused() {
        let ok = json!({"files": [{"name": "step.json", "content_type": "application/json", "size": 3}]});
        assert_eq!(parse_files(1, &ok).unwrap()[0].name, "step.json");
        assert!(parse_files(1, &json!({})).unwrap().is_empty());
        for name in ["../x", "a/b", "", ".."] {
            let bad = json!({"files": [{"name": name}]});
            assert!(parse_files(1, &bad).is_err(), "{name}");
        }
    }
}
