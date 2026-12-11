//! Recorded episodes as a LeRobot dataset, in its v2.1 layout:
//!
//! ```text
//! meta/info.json             the features, the rate, the paths
//! meta/episodes.jsonl        each episode's index, tasks and length
//! meta/tasks.jsonl           each task's index
//! meta/episodes_stats.jsonl  each episode's statistics, per numeric feature
//! data/chunk-000/episode_000000.parquet
//! videos/chunk-000/observation.images.<camera>/episode_000000.mp4
//! ```
//!
//! One row per step: `observation.state`, the numbers of the state it read
//! by their path in it ([`flatten_numbers`](super::flatten_numbers));
//! `action`, the first row of its chunk, the action the robot plays at the
//! step; `observation.capture_time_us`, the stamp of its capture; and the
//! indexes LeRobot keeps. A value a step does not have is NaN.
//!
//! Each camera is one H.264 video per episode, a frame per step moved from
//! the steps' `inputs.mp4` without decoding; a step without the camera's
//! frame shows the frame before it. The rows and the frames are played at
//! one rate, so a row's `timestamp` is its `frame_index` over `fps`, and the
//! capture's own time is in `observation.capture_time_us`.
//!
//! The statistics of the camera features are left out, as computing them
//! needs the pictures decoded: compute them in LeRobot when a policy
//! normalizes its images. The newer, multi-episode layout of LeRobot is
//! converted from this one with LeRobot's own converter.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parquet::basic::{LogicalType, Repetition, Type as PhysicalType};
use parquet::data_type::{FloatType, Int64Type};
use parquet::file::properties::WriterProperties;
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::types::{Type, TypePtr};
use serde_json::{json, Value};

use super::{
    camera_frames, first_actions, median_fps, mp4, states, CameraFrames, Columns, ExportError,
    ExportOptions,
};
use crate::results::EpisodeRecording;

/// The layout version written.
pub const CODEBASE_VERSION: &str = "v2.1";
/// Episodes per chunk folder.
pub const CHUNKS_SIZE: usize = 1_000;
/// The path of an episode's rows, with LeRobot's placeholders.
pub const DATA_PATH: &str = "data/chunk-{episode_chunk:03d}/episode_{episode_index:06d}.parquet";
/// The path of an episode's video of a camera, with LeRobot's placeholders.
pub const VIDEO_PATH: &str =
    "videos/chunk-{episode_chunk:03d}/{video_key}/episode_{episode_index:06d}.mp4";

/// What [`write`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exported {
    /// The episodes.
    pub episodes: usize,
    /// The rows, over every episode.
    pub frames: usize,
    /// The rate.
    pub fps: u32,
    /// The cameras, each a video per episode.
    pub cameras: Vec<String>,
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> ExportError + '_ {
    move |source| ExportError::Io {
        path: path.to_owned(),
        source,
    }
}

fn format_error(error: impl std::fmt::Display) -> ExportError {
    ExportError::Format(error.to_string())
}

/// The feature key of a camera.
pub fn video_key(camera: &str) -> String {
    format!("observation.images.{camera}")
}

fn episode_path(template: &str, episode: usize, video_key: &str) -> String {
    template
        .replace(
            "{episode_chunk:03d}",
            &format!("{:03}", episode / CHUNKS_SIZE),
        )
        .replace("{episode_index:06d}", &format!("{episode:06}"))
        .replace("{video_key}", video_key)
}

/// Writes `recordings`, one episode each in their order, as a LeRobot
/// dataset in `out`, which must not exist or be empty.
///
/// # Errors
///
/// [`ExportError::Exists`] when `out` holds anything, and nothing is
/// written. [`ExportError::Empty`] without a recording, or for one with no
/// step. [`ExportError::Mismatch`] when the recordings' cameras differ, in
/// their names or their pictures, or when a step has two state or action
/// values that flatten to one name. The errors of
/// [`camera_frames`](super::camera_frames). [`ExportError::Format`], before
/// anything is written, when the rate is above [`mp4::MAX_FPS`]; and
/// [`ExportError::Io`] or
/// [`ExportError::Format`] when writing fails, which may leave part of the
/// dataset written.
pub fn write(
    recordings: &[EpisodeRecording],
    out: &Path,
    options: &ExportOptions,
) -> Result<Exported, ExportError> {
    if fs::read_dir(out).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(ExportError::Exists(out.to_owned()));
    }
    if recordings.is_empty() {
        return Err(ExportError::Empty("no recording".into()));
    }
    if let Some(r) = recordings.iter().find(|r| r.steps.is_empty()) {
        return Err(ExportError::Empty(format!(
            "episode {} has no step",
            r.episode.episode_id
        )));
    }
    let fps = options.fps.unwrap_or_else(|| median_fps(recordings)).max(1);
    // Refused before anything is written, rather than at the first video.
    mp4::timescale(fps).map_err(|e| ExportError::Format(e.to_string()))?;

    let mut videos: Vec<Vec<CameraFrames>> = Vec::with_capacity(recordings.len());
    for recording in recordings {
        videos.push(camera_frames(recording)?);
    }
    let picture = |frames: &CameraFrames| {
        (
            frames.camera.clone(),
            frames.track.width,
            frames.track.height,
        )
    };
    let cameras: Vec<_> = videos[0].iter().map(picture).collect();
    if let Some(other) = videos
        .iter()
        .find(|v| v.iter().map(picture).collect::<Vec<_>>() != cameras)
    {
        return Err(ExportError::Mismatch(format!(
            "the episodes do not have the same cameras: {cameras:?} and {:?}",
            other.iter().map(picture).collect::<Vec<_>>()
        )));
    }

    let mut named_states = Vec::new();
    let mut named_actions = Vec::new();
    for recording in recordings {
        named_states.extend(states(recording)?);
        named_actions.extend(first_actions(&recording.steps));
    }
    let state = Columns::from_named(&named_states)?;
    let action = Columns::from_named(&named_actions)?;

    let mut tasks: Vec<String> = Vec::new();
    let mut episodes_meta = Vec::new();
    let mut stats_meta = Vec::new();
    let mut index = 0_usize;
    for (e, (recording, frames)) in recordings.iter().zip(&videos).enumerate() {
        let task = recording
            .episode
            .task
            .clone()
            .or_else(|| recording.steps.iter().find_map(|s| s.record.task.clone()))
            .unwrap_or_default();
        let task_index = match tasks.iter().position(|t| *t == task) {
            Some(i) => i,
            None => {
                tasks.push(task.clone());
                tasks.len() - 1
            }
        };
        let rows = recording.steps.len();
        let range = index..index + rows;
        let table = Table {
            state: (!state.names.is_empty()).then(|| &state.rows[range.clone()]),
            action: (!action.names.is_empty()).then(|| &action.rows[range.clone()]),
            capture_time_us: recording
                .steps
                .iter()
                .map(|s| s.record.capture_time_us)
                .collect(),
            timestamp: (0..rows).map(|i| i as f32 / fps as f32).collect(),
            frame_index: (0..rows as i64).collect(),
            episode_index: vec![e as i64; rows],
            index: range.clone().map(|i| i as i64).collect(),
            task_index: vec![task_index as i64; rows],
        };
        let path = out.join(episode_path(DATA_PATH, e, ""));
        create_parent(&path)?;
        table.write(&path)?;
        for camera in frames {
            let path = out.join(episode_path(VIDEO_PATH, e, &video_key(&camera.camera)));
            create_parent(&path)?;
            let samples: Vec<&[u8]> = camera.filled().iter().map(|s| s.data.as_slice()).collect();
            let track = &camera.track;
            let file = mp4::write_video(track.width, track.height, &track.avcc, &samples, fps)
                .map_err(|e| ExportError::Format(e.to_string()))?;
            fs::write(&path, file).map_err(io(&path))?;
        }
        episodes_meta.push(json!({"episode_index": e, "tasks": [task], "length": rows}));
        stats_meta.push(json!({"episode_index": e, "stats": table.stats()}));
        index += rows;
    }

    let mut features = serde_json::Map::new();
    for (camera, width, height) in &cameras {
        features.insert(
            video_key(camera),
            json!({
                "dtype": "video",
                "shape": [height, width, 3],
                "names": ["height", "width", "channels"],
                "info": {
                    "video.height": height,
                    "video.width": width,
                    "video.codec": "h264",
                    "video.pix_fmt": "yuv420p",
                    "video.is_depth_map": false,
                    "video.fps": fps,
                    "video.channels": 3,
                    "has_audio": false,
                },
            }),
        );
    }
    let vector = |columns: &Columns| json!({"dtype": "float32", "shape": [columns.names.len()], "names": columns.names});
    if !state.names.is_empty() {
        features.insert("observation.state".into(), vector(&state));
    }
    if !action.names.is_empty() {
        features.insert("action".into(), vector(&action));
    }
    for (name, dtype) in [
        ("observation.capture_time_us", "int64"),
        ("timestamp", "float32"),
        ("frame_index", "int64"),
        ("episode_index", "int64"),
        ("index", "int64"),
        ("task_index", "int64"),
    ] {
        features.insert(
            name.into(),
            json!({"dtype": dtype, "shape": [1], "names": null}),
        );
    }
    let episodes = recordings.len();
    let info = json!({
        "codebase_version": CODEBASE_VERSION,
        "robot_type": options.robot_type.as_deref().unwrap_or("unknown"),
        "total_episodes": episodes,
        "total_frames": index,
        "total_tasks": tasks.len(),
        "total_videos": episodes * cameras.len(),
        "total_chunks": episodes.div_ceil(CHUNKS_SIZE),
        "chunks_size": CHUNKS_SIZE,
        "fps": fps,
        "splits": {"train": format!("0:{episodes}")},
        "data_path": DATA_PATH,
        "video_path": if cameras.is_empty() { Value::Null } else { VIDEO_PATH.into() },
        "features": features,
    });
    let meta = out.join("meta");
    fs::create_dir_all(&meta).map_err(io(&meta))?;
    write_file(
        &meta.join("info.json"),
        &serde_json::to_vec_pretty(&info).unwrap(),
    )?;
    write_lines(&meta.join("episodes.jsonl"), &episodes_meta)?;
    let tasks: Vec<Value> = tasks
        .iter()
        .enumerate()
        .map(|(i, task)| json!({"task_index": i, "task": task}))
        .collect();
    write_lines(&meta.join("tasks.jsonl"), &tasks)?;
    write_lines(&meta.join("episodes_stats.jsonl"), &stats_meta)?;
    Ok(Exported {
        episodes,
        frames: index,
        fps,
        cameras: cameras.into_iter().map(|(camera, _, _)| camera).collect(),
    })
}

fn create_parent(path: &Path) -> Result<(), ExportError> {
    let parent = path.parent().map_or_else(PathBuf::new, Path::to_owned);
    fs::create_dir_all(&parent).map_err(io(&parent))
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), ExportError> {
    fs::write(path, bytes).map_err(io(path))
}

fn write_lines(path: &Path, lines: &[Value]) -> Result<(), ExportError> {
    let mut text = String::new();
    for line in lines {
        text.push_str(&line.to_string());
        text.push('\n');
    }
    write_file(path, text.as_bytes())
}

/// One episode's rows, column by column.
struct Table<'a> {
    state: Option<&'a [Vec<f64>]>,
    action: Option<&'a [Vec<f64>]>,
    capture_time_us: Vec<i64>,
    timestamp: Vec<f32>,
    frame_index: Vec<i64>,
    episode_index: Vec<i64>,
    index: Vec<i64>,
    task_index: Vec<i64>,
}

/// A column of the table.
enum Column<'a> {
    Vector(&'a [Vec<f64>]),
    Float(&'a [f32]),
    Long(&'a [i64]),
}

fn required(name: &str, physical: PhysicalType) -> Result<TypePtr, ExportError> {
    Ok(Arc::new(
        Type::primitive_type_builder(name, physical)
            .with_repetition(Repetition::REQUIRED)
            .build()
            .map_err(format_error)?,
    ))
}

/// A list of 32-bit floats, in the three-level form a list takes.
fn float_list(name: &str) -> Result<TypePtr, ExportError> {
    let list = Type::group_type_builder("list")
        .with_repetition(Repetition::REPEATED)
        .with_fields(vec![required("element", PhysicalType::FLOAT)?])
        .build()
        .map_err(format_error)?;
    Ok(Arc::new(
        Type::group_type_builder(name)
            .with_repetition(Repetition::REQUIRED)
            .with_logical_type(Some(LogicalType::List))
            .with_fields(vec![Arc::new(list)])
            .build()
            .map_err(format_error)?,
    ))
}

impl Table<'_> {
    fn columns(&self) -> Vec<(&'static str, Column<'_>)> {
        let mut columns = Vec::new();
        if let Some(state) = self.state {
            columns.push(("observation.state", Column::Vector(state)));
        }
        if let Some(action) = self.action {
            columns.push(("action", Column::Vector(action)));
        }
        columns.extend([
            (
                "observation.capture_time_us",
                Column::Long(&self.capture_time_us),
            ),
            ("timestamp", Column::Float(&self.timestamp)),
            ("frame_index", Column::Long(&self.frame_index)),
            ("episode_index", Column::Long(&self.episode_index)),
            ("index", Column::Long(&self.index)),
            ("task_index", Column::Long(&self.task_index)),
        ]);
        columns
    }

    fn write(&self, path: &Path) -> Result<(), ExportError> {
        let columns = self.columns();
        let fields = columns
            .iter()
            .map(|(name, column)| match column {
                Column::Vector(_) => float_list(name),
                Column::Float(_) => required(name, PhysicalType::FLOAT),
                Column::Long(_) => required(name, PhysicalType::INT64),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let schema = Arc::new(
            Type::group_type_builder("schema")
                .with_fields(fields)
                .build()
                .map_err(format_error)?,
        );
        let properties = Arc::new(
            WriterProperties::builder()
                .set_created_by(format!("reactor-robot {}", env!("CARGO_PKG_VERSION")))
                .build(),
        );
        let file = File::create(path).map_err(io(path))?;
        let mut writer =
            SerializedFileWriter::new(file, schema, properties).map_err(format_error)?;
        let mut group = writer.next_row_group().map_err(format_error)?;
        for (_, column) in &columns {
            let mut writer = group
                .next_column()
                .map_err(format_error)?
                .expect("a writer per column of the schema");
            match column {
                Column::Vector(rows) => {
                    let values: Vec<f32> = rows.iter().flatten().map(|v| *v as f32).collect();
                    let definition = vec![1_i16; values.len()];
                    let repetition: Vec<i16> = rows
                        .iter()
                        .flat_map(|row| (0..row.len()).map(|i| i16::from(i > 0)))
                        .collect();
                    writer
                        .typed::<FloatType>()
                        .write_batch(&values, Some(&definition), Some(&repetition))
                        .map_err(format_error)?;
                }
                Column::Float(values) => {
                    writer
                        .typed::<FloatType>()
                        .write_batch(values, None, None)
                        .map_err(format_error)?;
                }
                Column::Long(values) => {
                    writer
                        .typed::<Int64Type>()
                        .write_batch(values, None, None)
                        .map_err(format_error)?;
                }
            }
            writer.close().map_err(format_error)?;
        }
        group.close().map_err(format_error)?;
        writer.close().map_err(format_error)?;
        Ok(())
    }

    /// Each numeric feature's minimum, maximum, mean, standard deviation and
    /// count, per dimension, leaving NaN out.
    fn stats(&self) -> BTreeMap<&'static str, Value> {
        self.columns()
            .into_iter()
            .map(|(name, column)| {
                let rows: Vec<Vec<f64>> = match column {
                    Column::Vector(rows) => rows.to_vec(),
                    Column::Float(values) => values.iter().map(|v| vec![f64::from(*v)]).collect(),
                    Column::Long(values) => values.iter().map(|v| vec![*v as f64]).collect(),
                };
                (name, dimension_stats(&rows))
            })
            .collect()
    }
}

fn dimension_stats(rows: &[Vec<f64>]) -> Value {
    let width = rows.first().map_or(0, Vec::len);
    let mut min = Vec::with_capacity(width);
    let mut max = Vec::with_capacity(width);
    let mut mean = Vec::with_capacity(width);
    let mut std = Vec::with_capacity(width);
    for d in 0..width {
        let values: Vec<f64> = rows
            .iter()
            .filter_map(|r| r.get(d).copied())
            .filter(|v| !v.is_nan())
            .collect();
        if values.is_empty() {
            min.push(0.0);
            max.push(0.0);
            mean.push(0.0);
            std.push(0.0);
            continue;
        }
        let n = values.len() as f64;
        let m = values.iter().sum::<f64>() / n;
        min.push(values.iter().copied().fold(f64::INFINITY, f64::min));
        max.push(values.iter().copied().fold(f64::NEG_INFINITY, f64::max));
        mean.push(m);
        std.push((values.iter().map(|v| (v - m).powi(2)).sum::<f64>() / n).sqrt());
    }
    json!({"min": min, "max": max, "mean": mean, "std": std, "count": [rows.len()]})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_paths_follow_the_lerobot_templates() {
        assert_eq!(
            episode_path(DATA_PATH, 3, ""),
            "data/chunk-000/episode_000003.parquet"
        );
        assert_eq!(
            episode_path(VIDEO_PATH, 1_002, &video_key("scene")),
            "videos/chunk-001/observation.images.scene/episode_001002.mp4"
        );
    }

    #[test]
    fn statistics_leave_nan_out() {
        let stats = dimension_stats(&[vec![1.0, f64::NAN], vec![3.0, f64::NAN]]);
        assert_eq!(stats["min"], json!([1.0, 0.0]));
        assert_eq!(stats["max"], json!([3.0, 0.0]));
        assert_eq!(stats["mean"], json!([2.0, 0.0]));
        assert_eq!(stats["std"], json!([1.0, 0.0]));
        assert_eq!(stats["count"], json!([2]));
    }
}
