//! An episode's steps recorded to a directory, read back.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::protocol::{strings, EpisodeRecord, EpisodeStep, StepFileInfo, StepRecord};
use super::{
    io_error, malformed, ResultsError, EPISODE_FILE, RECORDING_FILE, STATE_FILE, STEPS_DIR,
    STEP_FILE,
};

/// The folder of step `step`, by its number in the step results, in a
/// recording.
pub fn step_folder(step: u64) -> String {
    format!("{step:08}")
}

/// An episode's steps, recorded to a directory by
/// [`StepResults::record_episode`](super::StepResults::record_episode).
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

pub(super) fn read_json(path: &Path) -> Result<Value, ResultsError> {
    let bytes = fs::read(path).map_err(io_error(path))?;
    serde_json::from_slice(&bytes).map_err(|e| malformed(path.display().to_string(), e.to_string()))
}

pub(super) fn write_json(path: &Path, value: &Value) -> Result<(), ResultsError> {
    let text = serde_json::to_vec_pretty(value).expect("JSON values serialize");
    fs::write(path, text).map_err(io_error(path))
}
