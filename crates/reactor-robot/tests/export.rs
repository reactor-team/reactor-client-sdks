//! An episode's step results, read from the session's step routes, recorded
//! to a directory, and exported as a LeRobot dataset and as an MCAP file,
//! each read back with its own format's reader.
//!
//! The step routes are played by [`StepRoutes`], which answers as a runtime
//! that saves a robot policy's steps does: a list of steps, each step's
//! `result.json` naming its files, and the files. The camera frames are real
//! H.264: `fixtures/inputs-1.mp4` and `inputs-2.mp4` hold one frame of each of
//! two cameras, as a step's `inputs.mp4` does.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::executor::block_on;
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::record::Field;
use reactor_core::error::CoreError;
use reactor_core::http::{HttpClient, HttpRequest, HttpResponse, StaticAuth};
use reactor_core::runtime::Platform;
use reactor_core::BoxFut;
use reactor_robot::export::{self, lerobot, mp4, ExportError, ExportOptions};
use reactor_robot::results::{
    EpisodeRecording, ResultsError, StepFileInfo, StepResults, STEPS_DIR,
};
use reactor_robot::EpisodeEnded;
use serde_json::{json, Value};

const API: &str = "http://runtime.test";
const SESSION: &str = "s-1";
const CAMERAS: [&str; 2] = ["scene", "wrist"];
const PERIOD_US: i64 = 50_000;

fn fixture(name: &str) -> Vec<u8> {
    fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .unwrap()
}

/// A fresh, empty directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "reactor-robot-export-{}-{name}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A request asked for: its URL and its headers.
type Asked = (String, Vec<(String, String)>);

/// The session's step routes: each URL's answer, a 202 first for those
/// listed in `pending`, and every URL asked for.
#[derive(Default)]
struct StepRoutes {
    answers: Mutex<HashMap<String, (u16, Vec<u8>)>>,
    pending: Mutex<HashMap<String, usize>>,
    asked: Mutex<Vec<Asked>>,
}

impl StepRoutes {
    fn answer(&self, path: &str, status: u16, body: Vec<u8>) {
        self.answers
            .lock()
            .unwrap()
            .insert(format!("{API}{path}"), (status, body));
    }

    /// Step `step` of the session, keeping `files`.
    fn step(&self, step: u64, files: &[(&str, Vec<u8>)]) {
        let listed: Vec<Value> = files
            .iter()
            .map(|(name, bytes)| json!({"name": name, "content_type": "application/octet-stream", "size": bytes.len()}))
            .collect();
        let result = json!({"step": step, "session_id": SESSION, "files": listed});
        self.answer(
            &format!("/sessions/{SESSION}/steps/{step}"),
            200,
            result.to_string().into_bytes(),
        );
        for (name, bytes) in files {
            self.answer(
                &format!("/sessions/{SESSION}/steps/{step}/{name}"),
                200,
                bytes.clone(),
            );
        }
    }

    fn asked(&self, path: &str) -> usize {
        let url = format!("{API}{path}");
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(u, _)| *u == url)
            .count()
    }
}

#[reactor_core::async_trait]
impl HttpClient for StepRoutes {
    async fn request(&self, request: HttpRequest) -> Result<HttpResponse, CoreError> {
        self.asked
            .lock()
            .unwrap()
            .push((request.url.clone(), request.headers.clone()));
        if let Some(left) = self.pending.lock().unwrap().get_mut(&request.url) {
            if *left > 0 {
                *left -= 1;
                return Ok(HttpResponse {
                    status: 202,
                    headers: vec![("Retry-After".into(), "0".into())],
                    body: Vec::new(),
                });
            }
        }
        let (status, body) = self
            .answers
            .lock()
            .unwrap()
            .get(&request.url)
            .cloned()
            .unwrap_or((404, b"{\"detail\": \"not found\"}".to_vec()));
        Ok(HttpResponse {
            status,
            headers: Vec::new(),
            body,
        })
    }
}

struct NoWait;

impl Platform for NoWait {
    fn sleep(&self, _duration: Duration) -> BoxFut<'static, ()> {
        Box::pin(async {})
    }
    fn now_ms(&self) -> f64 {
        0.0
    }
}

fn results(routes: &Arc<StepRoutes>) -> StepResults {
    StepResults::new(
        Arc::clone(routes) as _,
        Arc::new(StaticAuth(Some("token".into()))),
        Arc::new(NoWait),
        API,
        SESSION,
    )
}

/// The `step.json` of the step in folder `step`. The policy counts its
/// steps from 0 and the runtime its folders from 1, so the two differ.
fn step_json(step: u64, episode_id: u64, episode_step: u64, missing: &[&str]) -> Vec<u8> {
    let at = step as f64;
    json!({
        "step": step - 1,
        "capture_time_us": 1_000_000 + step as i64 * PERIOD_US,
        "episode_id": episode_id,
        "episode_step": episode_step,
        "sent": true,
        "chunk": [[at, at + 0.5], [at + 1.0, at + 1.5]],
        "dt_ms": 20.0,
        "names": ["j0", "j1"],
        "extra": {},
        "generate_ms": 4.0,
        "observation_age_ms": 6.0,
        "capture_to_action_ms": null,
        "task": "pick the cube",
        "skew_us": {"scene": 0},
        "repeated": [],
        "missing": missing,
    })
    .to_string()
    .into_bytes()
}

fn episode_json(episode_id: u64, steps: u64, outcome: Option<&str>) -> Vec<u8> {
    json!({
        "episode_id": episode_id, "task": "pick the cube", "seed": 7, "metadata": {"rig": "a"},
        "steps": steps, "duration_ms": steps as f64 * 50.0, "outcome": outcome,
        "ended_by": null, "reason": null,
    })
    .to_string()
    .into_bytes()
}

fn state_json(step: u64) -> Vec<u8> {
    json!({"joints": [step as f64, -(step as f64)], "gripper": step.is_multiple_of(2), "mode": "auto"})
        .to_string()
        .into_bytes()
}

/// `inputs-2.mp4` with only its first stream: a step that observed `scene`
/// and missed `wrist`.
fn scene_only() -> Vec<u8> {
    let tracks = mp4::read_video_tracks(&fixture("inputs-2.mp4")).unwrap();
    let scene = &tracks[0];
    mp4::write_video(
        scene.width,
        scene.height,
        &scene.avcc,
        &[&scene.samples[0].data],
        30,
    )
    .unwrap()
}

/// A session whose steps 1 and 2 ran in episode 1, 4 to 6 in episode 2,
/// and 7 in episode 3; step 3 kept no files, as one whose `generate()`
/// raised, and step 5 observed no `wrist`.
fn session() -> Arc<StepRoutes> {
    let routes = Arc::new(StepRoutes::default());
    routes.answer(
        &format!("/sessions/{SESSION}/steps"),
        200,
        br#"{"steps": [1, 2, 3, 4, 5, 6, 7]}"#.to_vec(),
    );
    for step in [1, 2] {
        routes.step(
            step,
            &[
                ("step.json", step_json(step, 1, step, &[])),
                ("episode.json", episode_json(1, step, None)),
            ],
        );
    }
    routes.step(3, &[]);
    for (step, inputs, missing) in [
        (4, fixture("inputs-1.mp4"), &[][..]),
        (5, scene_only(), &["wrist"][..]),
        (6, fixture("inputs-2.mp4"), &[][..]),
    ] {
        routes.step(
            step,
            &[
                ("step.json", step_json(step, 2, step - 3, missing)),
                ("episode.json", episode_json(2, step - 3, None)),
                ("inputs.mp4", inputs),
                ("state.json", state_json(step)),
            ],
        );
    }
    routes.step(
        7,
        &[
            ("step.json", step_json(7, 3, 1, &[])),
            ("episode.json", episode_json(3, 1, None)),
        ],
    );
    routes
}

fn cameras() -> Vec<String> {
    CAMERAS.iter().map(|c| c.to_string()).collect()
}

fn ended() -> EpisodeEnded {
    EpisodeEnded {
        id: 2,
        outcome: "success".into(),
        ended_by: Some("end_episode".into()),
        reason: Some("in the bin".into()),
        steps: 3,
        duration_ms: 160.0,
    }
}

fn record(dir: &Path) -> EpisodeRecording {
    let routes = session();
    block_on(results(&routes).record_episode(2, dir, &cameras(), Some(&ended()))).unwrap()
}

#[test]
fn an_episodes_steps_are_read_from_the_newest_back_and_stop_at_the_episode_before() {
    let routes = session();
    let steps = block_on(results(&routes).episode_steps(2)).unwrap();
    let numbers: Vec<u64> = steps.iter().map(|s| s.number).collect();
    let policy_steps: Vec<u64> = steps.iter().map(|s| s.record.step).collect();
    assert_eq!(policy_steps, [3, 4, 5]);
    assert_eq!(numbers, [4, 5, 6]);
    assert_eq!(steps[1].record.missing, ["wrist"]);
    assert!(steps
        .iter()
        .all(|s| s.has("inputs.mp4") && s.has("state.json")));
    assert!(steps.iter().all(|s| !s.has("result.json")));
    // Step 3 kept no step.json, and step 2, of the episode before, ends the
    // scan: step 1 is never asked for.
    assert_eq!(routes.asked(&format!("/sessions/{SESSION}/steps/1")), 0);
    // Every request under the API carries the token.
    let asked = routes.asked.lock().unwrap();
    assert!(asked.iter().all(|(_, headers)| headers
        .iter()
        .any(|(k, v)| k == "Authorization" && v == "Bearer token")));
}

/// The token goes only to URLs with the API's scheme and authority. A host
/// whose name merely starts like the API's, or another host altogether, is
/// sent neither the token nor the API-version headers, and is still read.
#[test]
fn a_download_url_on_another_authority_gets_no_credentials() {
    let routes = Arc::new(StepRoutes::default());
    let results = results(&routes);
    for (url, credentials) in [
        ("http://runtime.test.evil/inputs.mp4", false),
        ("https://cdn.example.com/inputs.mp4?signature=x", false),
        ("http://runtime.test/signed/inputs.mp4", true),
    ] {
        routes
            .answers
            .lock()
            .unwrap()
            .insert(url.into(), (200, b"frames".to_vec()));
        let file = StepFileInfo {
            name: "inputs.mp4".into(),
            content_type: "video/mp4".into(),
            size: 6,
            url: Some(url.into()),
        };
        assert_eq!(block_on(results.file(1, &file)).unwrap(), b"frames");
        let asked = routes.asked.lock().unwrap();
        let (asked_url, headers) = asked.last().unwrap();
        assert_eq!(asked_url, url);
        assert_eq!(
            headers
                .iter()
                .any(|(k, v)| k == "Authorization" && v == "Bearer token"),
            credentials,
            "{url}"
        );
        assert_eq!(!headers.is_empty(), credentials, "{url}");
    }
}

#[test]
fn a_step_still_being_written_is_asked_for_again() {
    let routes = session();
    let url = format!("{API}/sessions/{SESSION}/steps/6");
    routes.pending.lock().unwrap().insert(url, 2);
    let steps = block_on(results(&routes).episode_steps(2)).unwrap();
    assert_eq!(steps.len(), 3);
    assert_eq!(routes.asked(&format!("/sessions/{SESSION}/steps/6")), 3);
}

#[test]
fn a_session_without_step_results_says_so() {
    let routes = Arc::new(StepRoutes::default());
    let error = block_on(results(&routes).episode_steps(1)).unwrap_err();
    assert!(matches!(error, ResultsError::NotKept { .. }), "{error}");
    assert!(error.to_string().contains("300 s"));
    let routes = session();
    let error = block_on(results(&routes).record_episode(9, &TempDir::new("none").0, &[], None));
    assert!(matches!(
        error,
        Err(ResultsError::NoSteps { episode_id: 9 })
    ));
}

#[test]
fn a_recorded_episode_reads_back_with_its_end() {
    let dir = TempDir::new("record");
    let recorded = record(&dir.0);
    let loaded = EpisodeRecording::load(&dir.0).unwrap();
    assert_eq!(
        (&loaded.dir, &loaded.episode, &loaded.cameras),
        (&recorded.dir, &recorded.episode, &recorded.cameras)
    );
    // The same steps, each with the same files, now listed from the folder.
    let steps = |r: &EpisodeRecording| -> Vec<(u64, Value, Vec<String>)> {
        r.steps
            .iter()
            .map(|s| {
                let mut names: Vec<String> = s.files.iter().map(|f| f.name.clone()).collect();
                names.sort();
                (s.number, s.record.raw.clone(), names)
            })
            .collect()
    };
    assert_eq!(steps(&loaded), steps(&recorded));
    assert_eq!(loaded.session_id, SESSION);
    assert_eq!(loaded.cameras, CAMERAS);
    assert_eq!(loaded.episode.outcome.as_deref(), Some("success"));
    assert_eq!(loaded.episode.reason.as_deref(), Some("in the bin"));
    assert_eq!(loaded.episode.seed, Some(7));
    let step = &loaded.steps[0];
    assert_eq!(
        loaded.state(step).unwrap().unwrap()["joints"],
        json!([4.0, -4.0])
    );
    assert_eq!(
        loaded.file(step, "inputs.mp4").unwrap().unwrap(),
        fixture("inputs-1.mp4")
    );
    assert!(dir
        .0
        .join(STEPS_DIR)
        .join("00000006")
        .join("step.json")
        .is_file());

    // A directory that holds anything is never written to.
    let error = block_on(results(&session()).record_episode(2, &dir.0, &cameras(), None));
    assert!(matches!(error, Err(ResultsError::NotEmpty { .. })));
}

fn floats(field: &Field) -> Vec<f32> {
    let Field::ListInternal(list) = field else {
        panic!("not a list: {field:?}");
    };
    list.elements()
        .iter()
        .map(|f| match f {
            Field::Float(v) => *v,
            other => panic!("not a float: {other:?}"),
        })
        .collect()
}

/// A rate whose MP4 timescale does not fit in 32 bits is refused before
/// anything is written; the highest one that fits is exported.
#[test]
fn a_rate_too_high_for_the_videos_is_refused_before_writing() {
    let recording = TempDir::new("fps-src");
    let recorded = record(&recording.0);
    let options = |fps| ExportOptions {
        fps: Some(fps),
        robot_type: None,
    };
    let out = TempDir::new("fps-too-high");
    let error = lerobot::write(
        std::slice::from_ref(&recorded),
        &out.0,
        &options(mp4::MAX_FPS + 1),
    )
    .unwrap_err();
    assert!(matches!(error, ExportError::Format(_)), "{error}");
    assert!(!out.0.exists(), "nothing is written");
    let out = TempDir::new("fps-highest");
    let exported = lerobot::write(
        std::slice::from_ref(&recorded),
        &out.0,
        &options(mp4::MAX_FPS),
    )
    .unwrap();
    assert_eq!(exported.fps, mp4::MAX_FPS);
}

#[test]
fn a_recorded_episode_exports_to_a_lerobot_dataset() {
    let recording = TempDir::new("lerobot-src");
    let recorded = record(&recording.0);
    let out = TempDir::new("lerobot");
    let exported = lerobot::write(
        std::slice::from_ref(&recorded),
        &out.0,
        &ExportOptions {
            fps: None,
            robot_type: Some("test_arm".into()),
        },
    )
    .unwrap();
    assert_eq!(exported.episodes, 1);
    assert_eq!(exported.frames, 3);
    assert_eq!(exported.fps, 20, "the median gap between captures is 50 ms");
    assert_eq!(exported.cameras, CAMERAS);

    let info: Value =
        serde_json::from_slice(&fs::read(out.0.join("meta/info.json")).unwrap()).unwrap();
    assert_eq!(info["codebase_version"], "v2.1");
    assert_eq!(info["robot_type"], "test_arm");
    assert_eq!(info["total_frames"], 3);
    assert_eq!(info["total_videos"], 2);
    assert_eq!(info["fps"], 20);
    let features = &info["features"];
    assert_eq!(features["action"]["names"], json!(["j0", "j1"]));
    assert_eq!(
        features["observation.state"]["names"],
        json!(["gripper", "joints.0", "joints.1"])
    );
    assert_eq!(
        features["observation.images.scene"]["shape"],
        json!([48, 64, 3])
    );
    assert_eq!(features["observation.images.wrist"]["dtype"], "video");
    let tasks = fs::read_to_string(out.0.join("meta/tasks.jsonl")).unwrap();
    assert_eq!(tasks.trim(), r#"{"task":"pick the cube","task_index":0}"#);
    let episodes = fs::read_to_string(out.0.join("meta/episodes.jsonl")).unwrap();
    let episode: Value = serde_json::from_str(episodes.trim()).unwrap();
    assert_eq!(
        episode,
        json!({"episode_index": 0, "tasks": ["pick the cube"], "length": 3})
    );
    let stats = fs::read_to_string(out.0.join("meta/episodes_stats.jsonl")).unwrap();
    let stats: Value = serde_json::from_str(stats.trim()).unwrap();
    assert_eq!(stats["stats"]["action"]["max"], json!([6.0, 6.5]));

    // The rows, read back with the Parquet reader.
    let file = fs::File::open(out.0.join("data/chunk-000/episode_000000.parquet")).unwrap();
    let reader = SerializedFileReader::new(file).unwrap();
    assert_eq!(reader.metadata().file_metadata().num_rows(), 3);
    let rows: Vec<BTreeMap<String, Field>> = reader
        .get_row_iter(None)
        .unwrap()
        .map(|row| {
            row.unwrap()
                .get_column_iter()
                .map(|(name, field)| (name.clone(), field.clone()))
                .collect()
        })
        .collect();
    let columns: Vec<&String> = rows[0].keys().collect();
    assert_eq!(
        columns,
        [
            "action",
            "episode_index",
            "frame_index",
            "index",
            "observation.capture_time_us",
            "observation.state",
            "task_index",
            "timestamp"
        ]
    );
    for (i, row) in rows.iter().enumerate() {
        let step = i as f32 + 4.0;
        assert_eq!(
            floats(&row["action"]),
            [step, step + 0.5],
            "the first row of the chunk"
        );
        assert_eq!(
            floats(&row["observation.state"]),
            [f32::from(u8::from(i % 2 == 0)), step, -step]
        );
        assert_eq!(row["frame_index"], Field::Long(i as i64));
        assert_eq!(row["index"], Field::Long(i as i64));
        assert_eq!(row["episode_index"], Field::Long(0));
        assert_eq!(row["task_index"], Field::Long(0));
        assert_eq!(row["timestamp"], Field::Float(i as f32 / 20.0));
        assert_eq!(
            row["observation.capture_time_us"],
            Field::Long(1_000_000 + (i as i64 + 4) * PERIOD_US)
        );
    }

    // One video per camera, a frame per step: the wrist's missing frame at
    // step 5 is its frame of step 4.
    let first = mp4::read_video_tracks(&fixture("inputs-1.mp4")).unwrap();
    let second = mp4::read_video_tracks(&fixture("inputs-2.mp4")).unwrap();
    for (c, camera) in CAMERAS.iter().enumerate() {
        let path = out.0.join(format!(
            "videos/chunk-000/observation.images.{camera}/episode_000000.mp4"
        ));
        let tracks = mp4::read_video_tracks(&fs::read(path).unwrap()).unwrap();
        assert_eq!(tracks.len(), 1);
        let video = &tracks[0];
        assert_eq!((video.width, video.height), (64, 48));
        assert_eq!(video.avcc, first[c].avcc);
        let frames: Vec<&[u8]> = video.samples.iter().map(|s| s.data.as_slice()).collect();
        let at_five = if c == 0 { &second[0] } else { &first[1] };
        assert_eq!(
            frames,
            [
                first[c].samples[0].data.as_slice(),
                at_five.samples[0].data.as_slice(),
                second[c].samples[0].data.as_slice(),
            ]
        );
        assert!(video.samples.iter().all(|s| s.sync));
    }

    // A dataset is never written over.
    let again = lerobot::write(&[recorded], &out.0, &ExportOptions::default());
    assert!(matches!(again, Err(ExportError::Exists(_))));
}

#[test]
fn a_recorded_episode_exports_to_an_mcap_file() {
    let recording = TempDir::new("mcap-src");
    let recorded = record(&recording.0);
    let out = TempDir::new("mcap");
    fs::create_dir_all(&out.0).unwrap();
    let path = out.0.join("episode.mcap");
    let exported = export::mcap::write(std::slice::from_ref(&recorded), &path).unwrap();
    assert_eq!(exported.episodes, 1);
    assert_eq!(exported.cameras, CAMERAS);

    let bytes = fs::read(&path).unwrap();
    let summary = mcap::Summary::read(&bytes).unwrap().expect("a summary");
    assert_eq!(
        summary.stats.as_ref().unwrap().message_count,
        exported.messages
    );
    let mut topics: BTreeMap<String, Vec<(u64, Value)>> = BTreeMap::new();
    for message in mcap::MessageStream::new(&bytes).unwrap() {
        let message = message.unwrap();
        let schema = message
            .channel
            .schema
            .as_ref()
            .expect("every channel has a schema");
        assert_eq!(schema.encoding, "jsonschema");
        assert_eq!(message.channel.message_encoding, "json");
        let value: Value = serde_json::from_slice(&message.data).unwrap();
        topics
            .entry(message.channel.topic.clone())
            .or_default()
            .push((message.log_time, value));
    }
    let counts: BTreeMap<&str, usize> = topics.iter().map(|(t, m)| (t.as_str(), m.len())).collect();
    assert_eq!(
        counts,
        BTreeMap::from([
            ("/camera/scene", 3),
            ("/camera/wrist", 2),
            ("/episode", 1),
            ("/state", 3),
            ("/step", 3),
        ])
    );
    let (time, episode) = &topics["/episode"][0];
    assert_eq!(episode["outcome"], "success");
    assert_eq!(episode["session_id"], SESSION);
    assert_eq!(*time, (1_000_000 + 4 * PERIOD_US) as u64 * 1_000);
    let steps: Vec<u64> = topics["/step"]
        .iter()
        .map(|(_, s)| s["step"].as_u64().unwrap())
        .collect();
    assert_eq!(steps, [3, 4, 5], "the policy's steps, from folders 4 to 6");
    let (time, frame) = &topics["/camera/wrist"][1];
    assert_eq!(*time, (1_000_000 + 6 * PERIOD_US) as u64 * 1_000);
    assert_eq!(frame["format"], "h264");
    assert_eq!(frame["frame_id"], "wrist");
    // Annex B behind its SPS: a start code, then NAL type 7.
    let data = decode_base64(frame["data"].as_str().unwrap());
    assert_eq!(&data[..4], &[0, 0, 0, 1]);
    assert_eq!(data[4] & 0x1f, 7);

    let again = export::mcap::write(&[recorded], &path);
    assert!(matches!(again, Err(ExportError::Exists(_))));
}

#[test]
fn a_step_with_a_window_of_frames_is_refused() {
    let recording = TempDir::new("window");
    let recorded = record(&recording.0);
    let tracks = mp4::read_video_tracks(&fixture("inputs-1.mp4")).unwrap();
    let frame = tracks[0].samples[0].data.as_slice();
    let window = mp4::write_video(64, 48, &tracks[0].avcc, &[frame, frame], 30).unwrap();
    let scene_only = mp4::write_video(64, 48, &tracks[0].avcc, &[frame], 30).unwrap();
    // Step 5 observed only the scene: its file holds the scene's window.
    let step_dir = recorded.step_dir(&recorded.steps[1]);
    fs::write(step_dir.join("inputs.mp4"), &window).unwrap();
    let error = export::camera_frames(&recorded).unwrap_err();
    assert!(
        matches!(&error, ExportError::Inputs { step: 5, why } if why.contains("history")),
        "{error}"
    );
    // Nor is a file whose streams do not match the cameras observed.
    let step_dir = recorded.step_dir(&recorded.steps[0]);
    fs::write(step_dir.join("inputs.mp4"), &scene_only).unwrap();
    let error = export::camera_frames(&recorded).unwrap_err();
    assert!(
        matches!(&error, ExportError::Inputs { step: 4, .. }),
        "{error}"
    );
}

#[test]
fn episodes_with_other_cameras_do_not_share_a_dataset() {
    let first = TempDir::new("cams-a");
    let recorded = record(&first.0);
    let mut other = recorded.clone();
    other.cameras = vec!["wrist".into(), "scene".into()];
    let out = TempDir::new("cams-out");
    let error = lerobot::write(&[recorded, other], &out.0, &ExportOptions::default()).unwrap_err();
    assert!(matches!(error, ExportError::Mismatch(_)), "{error}");
}

fn decode_base64(text: &str) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0_u32;
    let mut count = 0;
    let mut out = Vec::new();
    for c in text.bytes().filter(|c| *c != b'=') {
        bits = (bits << 6) | ALPHABET.iter().position(|a| *a == c).unwrap() as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    out
}
