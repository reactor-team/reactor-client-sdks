//! Recorded episodes turned into the datasets robot learning reads:
//! a LeRobot dataset ([`lerobot`]) or an MCAP file ([`mcap`]).
//!
//! Both read the directories [`Robot::record_episode`] writes, one per
//! episode, and take one row per step of the policy: the capture it
//! observed, by its stamp; the state it read; the frame of each camera,
//! moved from the step's `inputs.mp4` without decoding it; and the chunk it
//! computed.
//!
//! The camera frames are kept only for a model that saves its
//! observations (`save_observations`), and as one frame per camera per
//! step: a model with a `history` above 1 saves a window of frames whose
//! newest does not decode on its own, and its steps are refused.
//!
//! [`Robot::record_episode`]: crate::Robot::record_episode

pub mod lerobot;
pub mod mcap;
pub mod mp4;

use std::collections::HashSet;
use std::path::PathBuf;

use serde_json::Value;

use crate::results::{EpisodeRecording, EpisodeStep, ResultsError, INPUTS_FILE};

/// Why an export failed.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// A recording could not be read.
    #[error(transparent)]
    Results(#[from] ResultsError),
    /// Nothing to export: no recording, or a recording with no step.
    #[error("nothing to export: {0}")]
    Empty(String),
    /// A step's `inputs.mp4` cannot be exported.
    #[error("step {step}: {why}")]
    Inputs {
        /// The step, by its folder in the recording.
        step: u64,
        /// Why.
        why: String,
    },
    /// The recordings do not fit in one dataset: their cameras, actions or
    /// pictures differ.
    #[error("{0}")]
    Mismatch(String),
    /// The output exists already, and nothing was written.
    #[error("{} exists already", .0.display())]
    Exists(PathBuf),
    /// Writing the output failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// What failed.
        source: std::io::Error,
    },
    /// The Parquet or MCAP writer failed.
    #[error("{0}")]
    Format(String),
}

/// How the datasets are written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportOptions {
    /// The rate the steps are played at, in frames a second. `None` takes
    /// the median rate of the captures, rounded.
    pub fps: Option<u32>,
    /// What a LeRobot dataset names its robot; `unknown` when `None`.
    pub robot_type: Option<String>,
}

/// The rate used when the recordings have no two steps to measure one by.
pub const DEFAULT_FPS: u32 = 30;

/// One camera's frames over an episode: at most one sample per step, each
/// decoding on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraFrames {
    /// The camera.
    pub camera: String,
    /// The track the frames came from, with no samples: its size and its
    /// parameter sets.
    pub track: mp4::VideoTrack,
    /// One entry per step of the episode, `None` where the step kept no
    /// frame of the camera.
    pub frames: Vec<Option<mp4::Sample>>,
}

/// The frames of each camera of `recording` with at least one, in the
/// order of its cameras.
///
/// # Errors
///
/// [`ExportError::Inputs`] when a step's `inputs.mp4` cannot be read, holds
/// another number of video streams than the cameras it observed, holds more
/// than one frame for a camera, or one that does not decode on its own, or
/// changes a camera's size or parameter sets.
pub fn camera_frames(recording: &EpisodeRecording) -> Result<Vec<CameraFrames>, ExportError> {
    let steps = recording.steps.len();
    let mut cameras: Vec<Option<CameraFrames>> = vec![None; recording.cameras.len()];
    for (index, step) in recording.steps.iter().enumerate() {
        let Some(bytes) = recording.file(step, INPUTS_FILE)? else {
            continue;
        };
        let inputs = |why: String| ExportError::Inputs {
            step: step.number,
            why,
        };
        let tracks = mp4::read_video_tracks(&bytes).map_err(|e| inputs(e.0))?;
        let observed: Vec<usize> = (0..recording.cameras.len())
            .filter(|&c| !step.record.missing.contains(&recording.cameras[c]))
            .collect();
        if tracks.len() != observed.len() {
            return Err(inputs(format!(
                "{INPUTS_FILE} holds {} video streams for the {} cameras observed",
                tracks.len(),
                observed.len()
            )));
        }
        for (c, mut track) in observed.into_iter().zip(tracks) {
            let camera = &recording.cameras[c];
            if track.samples.len() != 1 {
                return Err(inputs(format!(
                    "camera {camera} has {} frames, and only one a step is exported \
                     (a model with a history above 1)",
                    track.samples.len()
                )));
            }
            let sample = track.samples.pop().expect("one sample");
            if !sample.sync {
                return Err(inputs(format!(
                    "camera {camera}'s frame does not decode alone"
                )));
            }
            let slot = cameras[c].get_or_insert_with(|| CameraFrames {
                camera: camera.clone(),
                track: track.clone(),
                frames: vec![None; steps],
            });
            if (slot.track.width, slot.track.height, &slot.track.avcc)
                != (track.width, track.height, &track.avcc)
            {
                return Err(inputs(format!(
                    "camera {camera} changes its size or its encoding within the episode"
                )));
            }
            slot.frames[index] = Some(sample);
        }
    }
    Ok(cameras.into_iter().flatten().collect())
}

impl CameraFrames {
    /// A frame for every step: where a step kept none, the camera's frame
    /// of the step before, or of the first step with one.
    pub fn filled(&self) -> Vec<&mp4::Sample> {
        let first = self.frames.iter().flatten().next();
        let mut last = first;
        self.frames
            .iter()
            .map(|frame| {
                if frame.is_some() {
                    last = frame.as_ref();
                }
                last.expect("a camera has a frame")
            })
            .collect()
    }
}

/// The numbers of `value`, flattened depth first with their paths as names:
/// `{"arm": [0.1, 0.2], "gripper": 1}` is `arm.0`, `arm.1`, `gripper`.
/// Booleans count as 0 and 1; strings and nulls are left out.
pub fn flatten_numbers(value: &Value) -> Vec<(String, f64)> {
    fn walk(value: &Value, path: &str, out: &mut Vec<(String, f64)>) {
        let join = |key: &str| {
            if path.is_empty() {
                key.to_owned()
            } else {
                format!("{path}.{key}")
            }
        };
        match value {
            Value::Number(n) => {
                if let Some(n) = n.as_f64() {
                    out.push((path.to_owned(), n));
                }
            }
            Value::Bool(b) => out.push((path.to_owned(), f64::from(u8::from(*b)))),
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    walk(item, &join(&i.to_string()), out);
                }
            }
            Value::Object(fields) => {
                for (key, item) in fields {
                    walk(item, &join(key), out);
                }
            }
            Value::String(_) | Value::Null => {}
        }
    }
    let mut out = Vec::new();
    walk(value, "", &mut out);
    if let [(name, _)] = out.as_mut_slice() {
        if name.is_empty() {
            *name = "value".into();
        }
    }
    out
}

/// Columns over every step: the names in the order they first appear, and
/// for each step a value per name, NaN where the step has none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Columns {
    /// The names.
    pub names: Vec<String>,
    /// One row per step.
    pub rows: Vec<Vec<f64>>,
}

impl Columns {
    /// Columns from each step's named values.
    ///
    /// # Errors
    ///
    /// [`ExportError::Mismatch`] when one step names two values alike, as
    /// `{"a": {"b": 1}, "a.b": 2}` or `{"a": [1], "a.0": 2}` flatten to: one
    /// of them would be lost. A name repeated across steps is a column.
    pub fn from_named(steps: &[Vec<(String, f64)>]) -> Result<Columns, ExportError> {
        for step in steps {
            let mut seen = HashSet::new();
            if let Some((name, _)) = step.iter().find(|(name, _)| !seen.insert(name)) {
                return Err(ExportError::Mismatch(format!(
                    "a step has two values named {name:?}, so one would be lost"
                )));
            }
        }
        let mut names: Vec<String> = Vec::new();
        for step in steps {
            for (name, _) in step {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
        let rows = steps
            .iter()
            .map(|step| {
                names
                    .iter()
                    .map(|name| {
                        step.iter()
                            .find(|(n, _)| n == name)
                            .map_or(f64::NAN, |(_, v)| *v)
                    })
                    .collect()
            })
            .collect();
        Ok(Columns { names, rows })
    }
}

/// The state each step of `recording` read, flattened ([`flatten_numbers`]);
/// empty for a step that kept none.
///
/// # Errors
///
/// When a step's `state.json` cannot be read.
pub fn states(recording: &EpisodeRecording) -> Result<Vec<Vec<(String, f64)>>, ExportError> {
    recording
        .steps
        .iter()
        .map(|step| {
            Ok(recording
                .state(step)?
                .map(|state| flatten_numbers(&state))
                .unwrap_or_default())
        })
        .collect()
}

/// The first row of each step's chunk, the action the robot plays at the
/// step, by the chunk's column names, or `a0`, `a1`... when it left them
/// unnamed; empty for a step that computed no chunk.
pub fn first_actions(steps: &[EpisodeStep]) -> Vec<Vec<(String, f64)>> {
    steps
        .iter()
        .map(|step| {
            let step = &step.record;
            let Some(row) = step.chunk.as_ref().and_then(|c| c.first()) else {
                return Vec::new();
            };
            row.iter()
                .enumerate()
                .map(|(i, v)| {
                    let name = step
                        .names
                        .as_ref()
                        .and_then(|names| names.get(i))
                        .cloned()
                        .unwrap_or_else(|| format!("a{i}"));
                    (name, *v)
                })
                .collect()
        })
        .collect()
}

/// The steps' rate: the median gap between consecutive captures of each
/// recording, as whole frames a second, or [`DEFAULT_FPS`] without two
/// steps.
pub fn median_fps(recordings: &[EpisodeRecording]) -> u32 {
    let mut gaps: Vec<i64> = recordings
        .iter()
        .flat_map(|r| {
            r.steps
                .windows(2)
                .map(|w| w[1].record.capture_time_us - w[0].record.capture_time_us)
        })
        .filter(|gap| *gap > 0)
        .collect();
    if gaps.is_empty() {
        return DEFAULT_FPS;
    }
    gaps.sort_unstable();
    let median = gaps[gaps.len() / 2] as f64;
    (1e6 / median).round().clamp(1.0, 1_000.0) as u32
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0_u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_state_flattens_to_its_numbers_by_path() {
        let state = json!({"arm": [0.1, 0.2], "gripper": true, "name": "left", "pose": {"x": 3}});
        assert_eq!(
            flatten_numbers(&state),
            [
                ("arm.0".to_owned(), 0.1),
                ("arm.1".to_owned(), 0.2),
                ("gripper".to_owned(), 1.0),
                ("pose.x".to_owned(), 3.0),
            ]
        );
        assert_eq!(flatten_numbers(&json!(4)), [("value".to_owned(), 4.0)]);
        assert!(flatten_numbers(&json!({"name": "x"})).is_empty());
    }

    #[test]
    fn columns_take_every_name_and_fill_the_gaps_with_nan() {
        let columns = Columns::from_named(&[
            vec![("a".into(), 1.0)],
            vec![],
            vec![("b".into(), 2.0), ("a".into(), 3.0)],
        ])
        .unwrap();
        assert_eq!(columns.names, ["a", "b"]);
        assert_eq!(columns.rows[0][0], 1.0);
        assert!(columns.rows[0][1].is_nan() && columns.rows[1][0].is_nan());
        assert_eq!(columns.rows[2], [3.0, 2.0]);
    }

    #[test]
    fn a_step_with_two_values_flattened_alike_is_refused() {
        for state in [
            json!({"a": {"b": 1}, "a.b": 2}),
            json!({"a": [1], "a.0": 2}),
            json!({"a": {"0": 1}, "a.0": 2}),
        ] {
            let named = [vec![("x".into(), 0.0)], flatten_numbers(&state)];
            match Columns::from_named(&named) {
                Err(ExportError::Mismatch(why)) => assert!(why.contains("a."), "{why}"),
                other => panic!("{state}: expected Mismatch, got {other:?}"),
            }
        }
        // Chunk columns named alike are as ambiguous.
        let actions = [vec![("j0".into(), 1.0), ("j0".into(), 2.0)]];
        assert!(Columns::from_named(&actions).is_err());
    }

    #[test]
    fn base64_pads_to_whole_quads() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }
}
