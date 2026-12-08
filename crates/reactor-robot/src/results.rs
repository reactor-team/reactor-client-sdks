//! What a robot policy kept of each step, read back over HTTP, and an
//! episode's steps recorded to a directory.
//!
//! A model that saves step results keeps one folder per step of the policy,
//! served by the session's step routes:
//!
//! ```text
//! GET /sessions/{id}/steps                 {"steps": [1, 2, 3]}
//! GET /sessions/{id}/steps/{step}          the step's result.json, which lists its files
//! GET /sessions/{id}/steps/{step}/{name}   one of those files
//! ```
//!
//! Beside the runtime's own `result.json`, a robot policy's step keeps
//! `step.json` (what the step did: the capture it observed, its episode, the
//! chunk it computed and whether that chunk reached the clients) and
//! `episode.json` (its episode as it stood once the step was over). With the
//! model's `save_observations` on, it also keeps `inputs.mp4`, one H.264
//! stream per camera of the observation in the order the model declares its
//! cameras, and `state.json`, the state the policy read. A step whose
//! `generate()` raised keeps none of them.
//!
//! The folders are kept for [`STEP_RESULTS_RETENTION`], 300 s, from when each
//! was written, and are then deleted, whether the session still runs or not.
//! So an episode's results are read while the episode runs or shortly after:
//! [`StepResults::episode_steps`] lists its steps, and
//! [`StepResults::record_episode`] copies every file of them to a directory
//! that outlives the retention, which `reactor-robot export` turns into a
//! dataset. A step asked for while its folder is still being written is
//! answered 202, and asked for again after the wait the answer names.
//!
//! A recording directory holds:
//!
//! ```text
//! recording.json       {"session_id", "episode_id", "cameras", "steps"}
//! episode.json         the episode, with how it ended when the robot heard it
//! steps/00000007/      one folder per step, by its number in the session,
//!   step.json            with every file the step kept
//!   inputs.mp4
//!   state.json
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reactor_core::error::CoreError;
use reactor_core::http::{
    check_status, parse_retry_after_ms, same_origin, AuthRequest, HttpRequest, HttpResponse, Method,
};
use reactor_core::protocol::{API_ACCEPT_VERSION_HEADER, API_VERSION_HEADER, REACTOR_API_VERSION};
use reactor_core::{SharedAuth, SharedHttp, SharedPlatform};
use serde_json::{json, Map, Value};

use crate::actions::as_integer;
use crate::episode::EpisodeEnded;

/// How long the runtime keeps a step's folder once it is written.
pub const STEP_RESULTS_RETENTION: Duration = Duration::from_secs(300);

/// The runtime's own file in every step folder, which lists the others.
pub const RESULT_FILE: &str = "result.json";
/// What one step of the policy did.
pub const STEP_FILE: &str = "step.json";
/// The step's episode as it stood once the step was over.
pub const EPISODE_FILE: &str = "episode.json";
/// The camera frames the step observed, with the model's `save_observations`.
pub const INPUTS_FILE: &str = "inputs.mp4";
/// The state the step observed, with the model's `save_observations`.
pub const STATE_FILE: &str = "state.json";
/// What a recording directory holds: its session, episode, cameras and steps.
pub const RECORDING_FILE: &str = "recording.json";
/// The folder of a recording directory with one folder per step.
pub const STEPS_DIR: &str = "steps";

/// How many times a step still being written is asked for again.
const PENDING_RETRIES: u32 = 20;
/// The wait before asking again when a 202 names none.
const PENDING_WAIT: Duration = Duration::from_millis(500);
/// The longest wait a 202 may ask for before asking again.
const PENDING_WAIT_MAX: Duration = Duration::from_secs(5);

/// Why the step results of a session could not be read or recorded.
#[derive(Debug, thiserror::Error)]
pub enum ResultsError {
    /// The robot never connected to a session.
    #[error("the robot has no session to read step results from")]
    NoSession,
    /// The session's step results are not there: the model keeps none, or
    /// every folder aged out.
    #[error(
        "session {session_id} has no step results: the model keeps none, or they aged out \
         (each is kept {} s)",
        STEP_RESULTS_RETENTION.as_secs()
    )]
    NotKept {
        /// The session asked about.
        session_id: String,
    },
    /// A step, or one of its files, was listed and is gone: its folder aged
    /// out meanwhile.
    #[error(
        "step {step} of the session is gone: its folder aged out (each is kept {} s)",
        STEP_RESULTS_RETENTION.as_secs()
    )]
    Gone {
        /// The step.
        step: u64,
    },
    /// A step was still being written after every retry.
    #[error("step {step} was still being written after {PENDING_RETRIES} tries")]
    Pending {
        /// The step.
        step: u64,
    },
    /// The episode has no step with a `step.json` left: it ran no step, its
    /// steps' `generate()` raised, or their folders aged out.
    #[error("episode {episode_id} has no step results")]
    NoSteps {
        /// The episode.
        episode_id: u64,
    },
    /// The request failed, or was answered with an error.
    #[error(transparent)]
    Http(#[from] CoreError),
    /// A file of the step results, or of a recording, is not what it should
    /// be.
    #[error("{what} is malformed: {why}")]
    Malformed {
        /// The file, or the answer.
        what: String,
        /// What is wrong with it.
        why: String,
    },
    /// A recording directory exists and is not empty, so nothing was written.
    #[error("{} is not empty", path.display())]
    NotEmpty {
        /// The directory.
        path: PathBuf,
    },
    /// Reading or writing a recording failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// What failed.
        source: io::Error,
    },
}

fn malformed(what: impl Into<String>, why: impl Into<String>) -> ResultsError {
    ResultsError::Malformed {
        what: what.into(),
        why: why.into(),
    }
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> ResultsError + '_ {
    move |source| ResultsError::Io {
        path: path.to_owned(),
        source,
    }
}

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

fn strings(value: Option<&Value>) -> Option<Vec<String>> {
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

fn parse_files(step: u64, result: &Value) -> Result<Vec<StepFileInfo>, ResultsError> {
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

/// The step results of one session, read over HTTP.
#[derive(Clone)]
pub struct StepResults {
    http: SharedHttp,
    auth: SharedAuth,
    platform: SharedPlatform,
    api_url: String,
    session_id: String,
}

impl StepResults {
    /// The step results of session `session_id`, under `api_url`: the
    /// coordinator, or a local runtime, whose own routes they are.
    pub fn new(
        http: SharedHttp,
        auth: SharedAuth,
        platform: SharedPlatform,
        api_url: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            http,
            auth,
            platform,
            api_url: api_url.into().trim_end_matches('/').to_owned(),
            session_id: session_id.into(),
        }
    }

    /// The session they are of.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn route(&self, rest: &str) -> String {
        format!("{}/sessions/{}/steps{rest}", self.api_url, self.session_id)
    }

    /// GETs `url`, asking again while it is answered 202. The token and the
    /// API-version headers go only to URLs with the API's scheme and
    /// authority: a download URL elsewhere is signed, and gets neither.
    async fn get(&self, url: &str, step: Option<u64>) -> Result<HttpResponse, ResultsError> {
        let mut headers = Vec::new();
        if same_origin(url, &self.api_url) {
            headers.push((API_VERSION_HEADER.into(), REACTOR_API_VERSION.into()));
            headers.push((API_ACCEPT_VERSION_HEADER.into(), REACTOR_API_VERSION.into()));
            let request = AuthRequest::for_session(&self.session_id);
            if let Some(jwt) = self.auth.jwt(&request).await? {
                headers.push(("Authorization".into(), format!("Bearer {jwt}")));
            }
        }
        for _ in 0..=PENDING_RETRIES {
            let response = self
                .http
                .request(HttpRequest {
                    method: Method::Get,
                    url: url.to_owned(),
                    headers: headers.clone(),
                    body: None,
                })
                .await?;
            if response.status != 202 {
                return Ok(response);
            }
            let wait = response
                .header("retry-after")
                .and_then(parse_retry_after_ms)
                .map_or(PENDING_WAIT, |ms| Duration::from_secs_f64(ms / 1_000.0))
                .min(PENDING_WAIT_MAX);
            self.platform.sleep(wait).await;
        }
        Err(ResultsError::Pending {
            step: step.unwrap_or(0),
        })
    }

    async fn get_json(
        &self,
        url: &str,
        step: Option<u64>,
        what: &str,
    ) -> Result<Value, ResultsError> {
        let response = self.get(url, step).await?;
        if response.status == 404 {
            return Err(match step {
                Some(step) => ResultsError::Gone { step },
                None => ResultsError::NotKept {
                    session_id: self.session_id.clone(),
                },
            });
        }
        check_status(&response, what)?;
        serde_json::from_slice(&response.body).map_err(|e| malformed(what, e.to_string()))
    }

    /// The steps whose folders are complete, in order.
    ///
    /// # Errors
    ///
    /// [`ResultsError::NotKept`] when the session has no step results;
    /// [`ResultsError::Http`] when the request failed.
    pub async fn steps(&self) -> Result<Vec<u64>, ResultsError> {
        let what = "the session's step list";
        let list = self.get_json(&self.route(""), None, what).await?;
        list.get("steps")
            .and_then(Value::as_array)
            .and_then(|steps| steps.iter().map(Value::as_u64).collect::<Option<Vec<_>>>())
            .map(|mut steps| {
                steps.sort_unstable();
                steps
            })
            .ok_or_else(|| malformed(what, "steps must be a list of step numbers"))
    }

    /// Step `step`'s `result.json`.
    ///
    /// # Errors
    ///
    /// [`ResultsError::Gone`] when its folder aged out;
    /// [`ResultsError::Pending`] when it was still being written after every
    /// retry; [`ResultsError::Http`] when the request failed.
    pub async fn result(&self, step: u64) -> Result<Value, ResultsError> {
        let what = format!("{RESULT_FILE} of step {step}");
        self.get_json(&self.route(&format!("/{step}")), Some(step), &what)
            .await
    }

    /// The files step `step` kept, as its `result.json` lists them.
    ///
    /// # Errors
    ///
    /// As [`StepResults::result`], and [`ResultsError::Malformed`] for a
    /// listing it cannot read.
    pub async fn files(&self, step: u64) -> Result<Vec<StepFileInfo>, ResultsError> {
        parse_files(step, &self.result(step).await?)
    }

    /// The bytes of `file`, kept by step `step`.
    ///
    /// # Errors
    ///
    /// As [`StepResults::result`].
    pub async fn file(&self, step: u64, file: &StepFileInfo) -> Result<Vec<u8>, ResultsError> {
        let url = match &file.url {
            Some(url) if url.starts_with('/') => format!("{}{url}", self.api_url),
            Some(url) => url.clone(),
            None => self.route(&format!("/{step}/{}", file.name)),
        };
        let response = self.get(&url, Some(step)).await?;
        if response.status == 404 {
            return Err(ResultsError::Gone { step });
        }
        check_status(&response, &format!("{} of step {step}", file.name))?;
        Ok(response.body)
    }

    async fn json_file(&self, step: u64, file: &StepFileInfo) -> Result<Value, ResultsError> {
        let bytes = self.file(step, file).await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| malformed(format!("{} of step {step}", file.name), e.to_string()))
    }

    /// The steps of episode `episode_id` still kept, in order, each with
    /// its `step.json` and the files it kept.
    ///
    /// Reads the session's steps from the newest back, so an episode that
    /// just ran costs only its own steps and those after it. A step that
    /// kept no `step.json`, as one whose `generate()` raised, is left out,
    /// and so is one whose folder ages out while it is read.
    ///
    /// # Errors
    ///
    /// [`ResultsError::NotKept`] when the session has no step results; the
    /// errors of [`StepResults::result`] otherwise.
    pub async fn episode_steps(&self, episode_id: u64) -> Result<Vec<EpisodeStep>, ResultsError> {
        let mut found = Vec::new();
        for step in self.steps().await?.into_iter().rev() {
            let files = match self.files(step).await {
                Ok(files) => files,
                Err(ResultsError::Gone { .. }) => continue,
                Err(error) => return Err(error),
            };
            let Some(step_file) = files.iter().find(|f| f.name == STEP_FILE) else {
                continue;
            };
            let record = match self.json_file(step, step_file).await {
                Ok(value) => StepRecord::parse(&value)?,
                Err(ResultsError::Gone { .. }) => continue,
                Err(error) => return Err(error),
            };
            if record.episode_id < episode_id {
                break;
            }
            if record.episode_id == episode_id {
                let files = files
                    .into_iter()
                    .filter(|f| f.name != RESULT_FILE)
                    .collect();
                found.push(EpisodeStep {
                    number: step,
                    record,
                    files,
                });
            }
        }
        found.reverse();
        Ok(found)
    }

    /// Copies every file the steps of episode `episode_id` kept into `dir`,
    /// with the episode and `cameras`, the cameras of its observations in
    /// the order the model declares them; see the module's documentation
    /// for the layout.
    ///
    /// The episode is its last step's `episode.json`, completed with
    /// `ended` when the model announced its end after that step.
    ///
    /// # Errors
    ///
    /// [`ResultsError::NotEmpty`] when `dir` holds anything, and nothing is
    /// written. [`ResultsError::NoSteps`] when the episode has no step left.
    /// The errors of [`StepResults::episode_steps`], and
    /// [`ResultsError::Io`] when writing fails; `dir` may then hold part of
    /// the recording.
    pub async fn record_episode(
        &self,
        episode_id: u64,
        dir: &Path,
        cameras: &[String],
        ended: Option<&EpisodeEnded>,
    ) -> Result<EpisodeRecording, ResultsError> {
        if fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()) {
            return Err(ResultsError::NotEmpty {
                path: dir.to_owned(),
            });
        }
        let steps = self.episode_steps(episode_id).await?;
        let last = steps
            .last()
            .ok_or(ResultsError::NoSteps { episode_id })?
            .clone();
        let mut episode = match last.files.iter().find(|f| f.name == EPISODE_FILE) {
            Some(file) => EpisodeRecord::parse(&self.json_file(last.number, file).await?)?,
            None => return Err(malformed(EPISODE_FILE, "the last step kept none")),
        };
        if let Some(ended) = ended {
            episode.end_with(ended);
        }
        let steps_dir = dir.join(STEPS_DIR);
        for step in &steps {
            let folder = steps_dir.join(step_folder(step.number));
            fs::create_dir_all(&folder).map_err(io_error(&folder))?;
            for file in &step.files {
                let bytes = self.file(step.number, file).await?;
                let path = folder.join(&file.name);
                fs::write(&path, bytes).map_err(io_error(&path))?;
            }
        }
        let recording = EpisodeRecording {
            dir: dir.to_owned(),
            session_id: self.session_id.clone(),
            episode,
            cameras: cameras.to_vec(),
            steps,
        };
        recording.write_manifest()?;
        Ok(recording)
    }
}

/// The folder of step `step`, by its number in the step results, in a
/// recording.
pub fn step_folder(step: u64) -> String {
    format!("{step:08}")
}

/// An episode's steps, recorded to a directory by
/// [`StepResults::record_episode`].
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeRecording {
    /// The directory.
    pub dir: PathBuf,
    /// The session the episode ran in.
    pub session_id: String,
    /// The episode.
    pub episode: EpisodeRecord,
    /// The cameras of its observations, in the order the model declares
    /// them: the order of the streams of each step's `inputs.mp4`, less the
    /// cameras the step lists as missing.
    pub cameras: Vec<String>,
    /// Its steps, in order, each with the files the recording holds of it.
    pub steps: Vec<EpisodeStep>,
}

impl EpisodeRecording {
    /// Reads the recording in `dir`.
    ///
    /// # Errors
    ///
    /// [`ResultsError::Io`] when a file is missing or unreadable;
    /// [`ResultsError::Malformed`] when one cannot be read.
    pub fn load(dir: &Path) -> Result<EpisodeRecording, ResultsError> {
        let manifest = read_json(&dir.join(RECORDING_FILE))?;
        let what = RECORDING_FILE;
        let session_id = manifest
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed(what, "session_id must be a string"))?
            .to_owned();
        let cameras = strings(manifest.get("cameras"))
            .ok_or_else(|| malformed(what, "cameras must be a list of names"))?;
        let numbers = manifest
            .get("steps")
            .and_then(Value::as_array)
            .and_then(|steps| steps.iter().map(Value::as_u64).collect::<Option<Vec<_>>>())
            .ok_or_else(|| malformed(what, "steps must be a list of step numbers"))?;
        let episode = EpisodeRecord::parse(&read_json(&dir.join(EPISODE_FILE))?)?;
        let steps = numbers
            .into_iter()
            .map(|number| {
                let folder = dir.join(STEPS_DIR).join(step_folder(number));
                let record = StepRecord::parse(&read_json(&folder.join(STEP_FILE))?)?;
                let mut files = Vec::new();
                for entry in fs::read_dir(&folder).map_err(io_error(&folder))? {
                    let entry = entry.map_err(io_error(&folder))?;
                    let size = entry.metadata().map_err(io_error(&entry.path()))?.len();
                    files.push(StepFileInfo {
                        name: entry.file_name().to_string_lossy().into_owned(),
                        content_type: String::new(),
                        size,
                        url: None,
                    });
                }
                files.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(EpisodeStep {
                    number,
                    record,
                    files,
                })
            })
            .collect::<Result<Vec<_>, ResultsError>>()?;
        Ok(EpisodeRecording {
            dir: dir.to_owned(),
            session_id,
            episode,
            cameras,
            steps,
        })
    }

    /// The folder of `step` in the recording.
    pub fn step_dir(&self, step: &EpisodeStep) -> PathBuf {
        self.dir.join(STEPS_DIR).join(step_folder(step.number))
    }

    /// The bytes of `name` kept by `step`, or `None` when it kept none.
    ///
    /// # Errors
    ///
    /// [`ResultsError::Io`] when the file exists and cannot be read.
    pub fn file(&self, step: &EpisodeStep, name: &str) -> Result<Option<Vec<u8>>, ResultsError> {
        let path = self.step_dir(step).join(name);
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(&path)(error)),
        }
    }

    /// The state `step` observed, or `None` when it kept none.
    ///
    /// # Errors
    ///
    /// As [`EpisodeRecording::file`], and [`ResultsError::Malformed`] when
    /// it is not JSON.
    pub fn state(&self, step: &EpisodeStep) -> Result<Option<Value>, ResultsError> {
        self.file(step, STATE_FILE)?
            .map(|bytes| {
                serde_json::from_slice(&bytes).map_err(|e| {
                    malformed(
                        format!("{STATE_FILE} of step {}", step.number),
                        e.to_string(),
                    )
                })
            })
            .transpose()
    }

    /// Writes `recording.json` and `episode.json`; the steps' folders are
    /// written as they are read.
    ///
    /// # Errors
    ///
    /// [`ResultsError::Io`] when writing fails.
    pub fn write_manifest(&self) -> Result<(), ResultsError> {
        fs::create_dir_all(&self.dir).map_err(io_error(&self.dir))?;
        let manifest = json!({
            "session_id": self.session_id,
            "episode_id": self.episode.episode_id,
            "cameras": self.cameras,
            "steps": self.steps.iter().map(|s| s.number).collect::<Vec<_>>(),
        });
        write_json(&self.dir.join(RECORDING_FILE), &manifest)?;
        write_json(&self.dir.join(EPISODE_FILE), &self.episode.to_json())
    }
}

fn read_json(path: &Path) -> Result<Value, ResultsError> {
    let bytes = fs::read(path).map_err(io_error(path))?;
    serde_json::from_slice(&bytes).map_err(|e| malformed(path.display().to_string(), e.to_string()))
}

fn write_json(path: &Path, value: &Value) -> Result<(), ResultsError> {
    let text = serde_json::to_vec_pretty(value).expect("JSON values serialize");
    fs::write(path, text).map_err(io_error(path))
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
