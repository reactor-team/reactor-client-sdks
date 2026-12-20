//! The step results of a session, read over HTTP from the session's step
//! routes, and an episode's steps recorded from them.

use std::fs;
use std::path::Path;
use std::time::Duration;

use reactor_core::http::{
    check_status, parse_retry_after_ms, same_origin, AuthRequest, HttpRequest, HttpResponse, Method,
};
use reactor_core::protocol::{API_ACCEPT_VERSION_HEADER, API_VERSION_HEADER, REACTOR_API_VERSION};
use reactor_core::{SharedAuth, SharedHttp, SharedPlatform};
use serde_json::Value;

use crate::episode::EpisodeEnded;

use super::protocol::{parse_files, EpisodeRecord, EpisodeStep, StepFileInfo, StepRecord};
use super::recording::{step_folder, EpisodeRecording};
use super::{
    io_error, malformed, ResultsError, EPISODE_FILE, PENDING_RETRIES, PENDING_WAIT,
    PENDING_WAIT_MAX, RESULT_FILE, STEPS_DIR, STEP_FILE,
};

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
