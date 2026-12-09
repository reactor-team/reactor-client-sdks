//! Recorded episodes as one MCAP file, with JSON messages:
//!
//! | topic              | schema                    | one message per                 |
//! |--------------------|---------------------------|---------------------------------|
//! | `/episode`         | `reactor.robot.Episode`   | episode, at its first capture   |
//! | `/step`            | `reactor.robot.Step`      | step: its `step.json`           |
//! | `/state`           | `reactor.robot.State`     | step that kept its state        |
//! | `/camera/<camera>` | `foxglove.CompressedVideo`| step that kept the camera's frame |
//!
//! Each message is logged at the stamp of the step's capture, on the
//! robot's clock, in nanoseconds. A camera frame is H.264 in Annex B with
//! its parameter sets, so every frame decodes on its own, as Foxglove reads
//! it.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use ::mcap::records::MessageHeader;
use ::mcap::{WriteOptions, Writer};
use serde_json::{json, Value};

use super::{base64, camera_frames, ExportError};
use crate::results::EpisodeRecording;

/// The profile the file declares.
pub const PROFILE: &str = "";
/// The topic of each episode.
pub const EPISODE_TOPIC: &str = "/episode";
/// The topic of each step.
pub const STEP_TOPIC: &str = "/step";
/// The topic of each step's state.
pub const STATE_TOPIC: &str = "/state";

/// The topic of a camera's frames.
pub fn camera_topic(camera: &str) -> String {
    format!("/camera/{camera}")
}

/// What [`write`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exported {
    /// The episodes.
    pub episodes: usize,
    /// The messages, over every topic.
    pub messages: u64,
    /// The cameras with at least one frame.
    pub cameras: Vec<String>,
}

fn format_error(error: impl std::fmt::Display) -> ExportError {
    ExportError::Format(error.to_string())
}

const COMPRESSED_VIDEO_SCHEMA: &str = r#"{
  "title": "foxglove.CompressedVideo",
  "description": "A single frame of a compressed video bitstream",
  "type": "object",
  "properties": {
    "timestamp": {
      "type": "object",
      "properties": {"sec": {"type": "integer", "minimum": 0}, "nsec": {"type": "integer", "minimum": 0, "maximum": 999999999}}
    },
    "frame_id": {"type": "string"},
    "data": {"type": "string", "contentEncoding": "base64"},
    "format": {"type": "string"}
  }
}"#;

const STEP_SCHEMA: &str = r#"{
  "title": "reactor.robot.Step",
  "description": "What one step of the policy did: the capture it observed, its episode, and the chunk it computed",
  "type": "object",
  "properties": {
    "step": {"type": "integer"},
    "capture_time_us": {"type": "integer"},
    "episode_id": {"type": "integer"},
    "episode_step": {"type": "integer"},
    "sent": {"type": "boolean"},
    "chunk": {"type": ["array", "null"], "items": {"type": "array", "items": {"type": "number"}}},
    "dt_ms": {"type": ["number", "null"]},
    "names": {"type": ["array", "null"], "items": {"type": "string"}}
  }
}"#;

const EPISODE_SCHEMA: &str = r#"{
  "title": "reactor.robot.Episode",
  "description": "An episode: its task, seed and metadata, and how it ended",
  "type": "object",
  "properties": {
    "session_id": {"type": "string"},
    "episode_id": {"type": "integer"},
    "task": {"type": ["string", "null"]},
    "result": {"type": ["string", "null"]},
    "reason": {"type": ["string", "null"]},
    "detail": {"type": ["string", "null"]},
    "steps": {"type": "integer"},
    "duration_ms": {"type": "number"}
  }
}"#;

const STATE_SCHEMA: &str = r#"{
  "title": "reactor.robot.State",
  "description": "The robot state a step observed, as the robot sent it",
  "type": "object"
}"#;

fn log_time(capture_time_us: i64) -> u64 {
    u64::try_from(capture_time_us)
        .unwrap_or(0)
        .saturating_mul(1_000)
}

/// Writes `recordings`, in their order, as one MCAP file at `out`, which
/// must not exist.
///
/// # Errors
///
/// [`ExportError::Exists`] when `out` exists, and nothing is written.
/// [`ExportError::Empty`] without a recording. The errors of
/// [`camera_frames`](super::camera_frames), and [`ExportError::Io`] or
/// [`ExportError::Format`] when writing fails, which may leave part of the
/// file written.
pub fn write(recordings: &[EpisodeRecording], out: &Path) -> Result<Exported, ExportError> {
    if out.exists() {
        return Err(ExportError::Exists(out.to_owned()));
    }
    if recordings.is_empty() {
        return Err(ExportError::Empty("no recording".into()));
    }
    let frames = recordings
        .iter()
        .map(camera_frames)
        .collect::<Result<Vec<_>, _>>()?;
    let file = File::create(out).map_err(|source| ExportError::Io {
        path: out.to_owned(),
        source,
    })?;
    let options = WriteOptions::new()
        .compression(None)
        .profile(PROFILE)
        .library(format!("reactor-robot {}", env!("CARGO_PKG_VERSION")));
    let mut writer = options.create(BufWriter::new(file)).map_err(format_error)?;

    let none = BTreeMap::new();
    let channel = |writer: &mut Writer<_>, topic: &str, name: &str, schema: &str| {
        let schema = writer
            .add_schema(name, "jsonschema", schema.as_bytes())
            .map_err(format_error)?;
        writer
            .add_channel(schema, topic, "json", &none)
            .map_err(format_error)
    };
    let episode_channel = channel(
        &mut writer,
        EPISODE_TOPIC,
        "reactor.robot.Episode",
        EPISODE_SCHEMA,
    )?;
    let step_channel = channel(&mut writer, STEP_TOPIC, "reactor.robot.Step", STEP_SCHEMA)?;
    let state_channel = channel(
        &mut writer,
        STATE_TOPIC,
        "reactor.robot.State",
        STATE_SCHEMA,
    )?;
    let mut camera_channels: BTreeMap<String, u16> = BTreeMap::new();
    for camera in frames.iter().flatten() {
        if !camera_channels.contains_key(&camera.camera) {
            let id = channel(
                &mut writer,
                &camera_topic(&camera.camera),
                "foxglove.CompressedVideo",
                COMPRESSED_VIDEO_SCHEMA,
            )?;
            camera_channels.insert(camera.camera.clone(), id);
        }
    }

    let mut sequence = 0_u32;
    let mut messages = 0_u64;
    let mut put = |writer: &mut Writer<_>, channel_id: u16, time: u64, value: &Value| {
        sequence += 1;
        messages += 1;
        let header = MessageHeader {
            channel_id,
            sequence,
            log_time: time,
            publish_time: time,
        };
        writer
            .write_to_known_channel(&header, value.to_string().as_bytes())
            .map_err(format_error)
    };
    for (recording, cameras) in recordings.iter().zip(&frames) {
        let start = recording
            .steps
            .first()
            .map_or(0, |s| log_time(s.record.capture_time_us));
        let mut episode = recording.episode.to_json();
        episode["session_id"] = recording.session_id.clone().into();
        put(&mut writer, episode_channel, start, &episode)?;
        for (index, step) in recording.steps.iter().enumerate() {
            let time = log_time(step.record.capture_time_us);
            put(&mut writer, step_channel, time, &step.record.raw)?;
            if let Some(state) = recording.state(step)? {
                put(&mut writer, state_channel, time, &state)?;
            }
            for camera in cameras {
                let Some(sample) = &camera.frames[index] else {
                    continue;
                };
                let data = camera
                    .track
                    .annex_b(sample)
                    .map_err(|e| ExportError::Inputs {
                        step: step.number,
                        why: e.0,
                    })?;
                let frame = json!({
                    "timestamp": {"sec": time / 1_000_000_000, "nsec": time % 1_000_000_000},
                    "frame_id": camera.camera,
                    "data": base64(&data),
                    "format": "h264",
                });
                put(&mut writer, camera_channels[&camera.camera], time, &frame)?;
            }
        }
    }
    writer.finish().map_err(format_error)?;
    Ok(Exported {
        episodes: recordings.len(),
        messages,
        cameras: camera_channels.into_keys().collect(),
    })
}
