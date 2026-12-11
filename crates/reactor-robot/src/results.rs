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

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reactor_core::error::CoreError;

mod client;
mod protocol;
mod recording;

pub use client::StepResults;
pub use protocol::{EpisodeRecord, EpisodeStep, StepFileInfo, StepRecord};
pub use recording::{step_folder, EpisodeRecording};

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
