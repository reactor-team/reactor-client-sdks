//! `reactor-robot`, the robot SDK's command-line tool.
//!
//! `reactor-robot replay` connects a robot to a policy model, plays a recorded
//! robot back to it at the recording's rate and stamps, with faults injected
//! on the way, and reports what the model made of it. See
//! [`reactor_robot::replay`] for the recording and the faults, and `USAGE`
//! below for the command line.
//!
//! `reactor-robot export` turns episodes a robot recorded from a model's step
//! results (`Robot::record_episode`) into a LeRobot dataset or an MCAP file.
//! It is built with this crate's `export` feature; without it, the command
//! says so. See `reactor_robot::export`.
//!
//! What it prints on stdout is one JSON object per line, each with an
//! `event`:
//!
//! - `connected`: the `session_id` and the `cameras` published;
//! - `status`: each `robot_status` the model sent, with `sent_capture`, the
//!   recording's index of the newest capture the robot had taken an item of
//!   by then (`null` before the first);
//! - `done`: the replay's `report`, the `actions` received, and the newest
//!   `status`, asked for once the replay is over;
//! - `exported`: the `format`, the `out` path, and the `episodes`, rows or
//!   messages, and `cameras` written.
//!
//! Logs go to stderr. It exits with 0 once the replay or the export is over,
//! 1 when it could not connect, the replay failed or the export failed, and 2
//! for a command line it cannot read.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use reactor_robot::replay::{self, Fault, Recording, ReplayReport, ScheduledSend};
use reactor_robot::send::SendError;
use reactor_robot::status::GET_ROBOT_STATUS;
use reactor_robot::{RobotConfig, RobotStatus};
use reactor_robot_ffi::robot::{block_on, connect, ReactorRobot};
use serde_json::{json, Map, Value};

const USAGE: &str = "\
usage: reactor-robot replay <RECORDING> --model <MODEL> [options]
       reactor-robot export <EPISODE>... --format lerobot|mcap --out <PATH> [options]

Plays the recording in the directory RECORDING (its captures.jsonl and the
RGB8 frames it names) to a session of MODEL, at the rate and with the stamps
it was recorded with, and prints what the model reports, one JSON object per
line.

options:
  --api-url URL         the coordinator, or the local runtime with --local
                        (default: https://api.reactor.inc)
  --local               talk to a local runtime, without a token
  --delay TRACK=MS[@FROM[..TO]]
                        send TRACK's items MS later than recorded
  --drop TRACK=N[@FROM[..TO]]
                        never send one in N of TRACK's items (1: all of them)
  --shift TRACK=MS[@FROM[..TO]]
                        move TRACK's stamps by MS, which may be negative
  --cut INDEX:MS        take the link down for MS from capture INDEX: frames
                        due meanwhile are lost, states are held until it is back
  --settle-ms MS        wait this long after the last capture before reading
                        the final status (default: 2000)

TRACK is a camera, `state`, or `*` for every track. FROM and TO are capture
indexes in the recording, TO excluded; without them a fault applies to every
capture. Each fault may be given more than once.

A session on the coordinator takes a token from the REACTOR_JWT environment
variable.

export writes the episodes recorded in the directories EPISODE, in that order,
as one LeRobot dataset (a new directory OUT) or one MCAP file (a new file OUT).
A model keeps each step's results for 300 s: record an episode before then.

export options:
  --fps N               the rate of the dataset's rows and videos (default: the
                        median rate of the captures)
  --robot-type NAME     the robot_type of a LeRobot dataset (default: unknown)";

const DEFAULT_API_URL: &str = "https://api.reactor.inc";
const JWT_ENV: &str = "REACTOR_JWT";
const DEFAULT_SETTLE_MS: u64 = 2_000;
/// How long to wait for the reply to the final `get_robot_status`.
const FINAL_STATUS_TIMEOUT: Duration = Duration::from_secs(3);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("replay") => match ReplayArgs::parse(&args[1..]) {
            Ok(Some(replay)) => run_replay(replay),
            Ok(None) => {
                println!("{USAGE}");
                ExitCode::SUCCESS
            }
            Err(message) => usage_error(&message),
        },
        Some("export") => match ExportArgs::parse(&args[1..]) {
            Ok(Some(export)) => run_export(export),
            Ok(None) => {
                println!("{USAGE}");
                ExitCode::SUCCESS
            }
            Err(message) => usage_error(&message),
        },
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some(other) => usage_error(&format!("unknown command {other:?}")),
        None => usage_error("no command"),
    }
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("reactor-robot: {message}\n\n{USAGE}");
    ExitCode::from(2)
}

/// The command line of `reactor-robot replay`.
struct ReplayArgs {
    recording: PathBuf,
    model: String,
    api_url: String,
    local: bool,
    faults: Vec<Fault>,
    settle: Duration,
}

impl ReplayArgs {
    /// Reads the arguments after `replay`; `None` when help was asked for.
    fn parse(args: &[String]) -> Result<Option<ReplayArgs>, String> {
        let mut recording = None;
        let mut model = None;
        let mut api_url = DEFAULT_API_URL.to_owned();
        let mut local = false;
        let mut faults = Vec::new();
        let mut settle_ms = DEFAULT_SETTLE_MS;
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            // `--flag=value` as well as `--flag value`.
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) if arg.starts_with("--") => (flag, Some(value.to_owned())),
                _ => (arg.as_str(), None),
            };
            let mut value = || {
                inline
                    .clone()
                    .or_else(|| rest.next().cloned())
                    .ok_or_else(|| format!("{flag} needs a value"))
            };
            let fault_error = |e: replay::ReplayError| e.to_string();
            match flag {
                "-h" | "--help" => return Ok(None),
                "--model" => model = Some(value()?),
                "--api-url" => api_url = value()?,
                "--local" => local = true,
                "--delay" => faults.push(Fault::delay(&value()?).map_err(fault_error)?),
                "--drop" => faults.push(Fault::drop(&value()?).map_err(fault_error)?),
                "--shift" => faults.push(Fault::shift(&value()?).map_err(fault_error)?),
                "--cut" => faults.push(Fault::cut(&value()?).map_err(fault_error)?),
                "--settle-ms" => {
                    let raw = value()?;
                    settle_ms = raw
                        .parse()
                        .map_err(|_| format!("--settle-ms {raw:?} is not milliseconds"))?;
                }
                _ if flag.starts_with('-') => return Err(format!("unknown option {flag}")),
                _ if recording.is_none() => recording = Some(PathBuf::from(arg)),
                _ => return Err(format!("unexpected argument {arg:?}")),
            }
        }
        Ok(Some(ReplayArgs {
            recording: recording.ok_or("no recording directory")?,
            model: model.ok_or("--model is required")?,
            api_url,
            local,
            faults,
            settle: Duration::from_millis(settle_ms),
        }))
    }
}

/// What `reactor-robot export` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    LeRobot,
    Mcap,
}

/// The command line of `reactor-robot export`.
#[derive(Debug)]
struct ExportArgs {
    episodes: Vec<PathBuf>,
    format: ExportFormat,
    out: PathBuf,
    fps: Option<u32>,
    robot_type: Option<String>,
}

impl ExportArgs {
    /// Reads the arguments after `export`; `None` when help was asked for.
    fn parse(args: &[String]) -> Result<Option<ExportArgs>, String> {
        let mut episodes = Vec::new();
        let mut format = None;
        let mut out = None;
        let mut fps = None;
        let mut robot_type = None;
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) if arg.starts_with("--") => (flag, Some(value.to_owned())),
                _ => (arg.as_str(), None),
            };
            let mut value = || {
                inline
                    .clone()
                    .or_else(|| rest.next().cloned())
                    .ok_or_else(|| format!("{flag} needs a value"))
            };
            match flag {
                "-h" | "--help" => return Ok(None),
                "--format" => {
                    format = Some(match value()?.as_str() {
                        "lerobot" => ExportFormat::LeRobot,
                        "mcap" => ExportFormat::Mcap,
                        other => return Err(format!("--format {other:?}: lerobot or mcap")),
                    });
                }
                "--out" => out = Some(PathBuf::from(value()?)),
                "--fps" => {
                    let raw = value()?;
                    fps = Some(
                        raw.parse()
                            .ok()
                            .filter(|fps| *fps > 0)
                            .ok_or_else(|| format!("--fps {raw:?} is not a rate above 0"))?,
                    );
                }
                "--robot-type" => robot_type = Some(value()?),
                _ if flag.starts_with('-') => return Err(format!("unknown option {flag}")),
                _ => episodes.push(PathBuf::from(arg)),
            }
        }
        if episodes.is_empty() {
            return Err("no episode directory".into());
        }
        Ok(Some(ExportArgs {
            episodes,
            format: format.ok_or("--format is required")?,
            out: out.ok_or("--out is required")?,
            fps,
            robot_type,
        }))
    }
}

#[cfg(feature = "export")]
fn run_export(args: ExportArgs) -> ExitCode {
    use reactor_robot::export::{lerobot, mcap, ExportOptions};
    use reactor_robot::EpisodeRecording;

    let mut recordings = Vec::with_capacity(args.episodes.len());
    for dir in &args.episodes {
        match EpisodeRecording::load(dir) {
            Ok(recording) => recordings.push(recording),
            Err(error) => return failed(&format!("{}: {error}", dir.display())),
        }
    }
    let written = match args.format {
        ExportFormat::LeRobot => {
            let options = ExportOptions {
                fps: args.fps,
                robot_type: args.robot_type,
            };
            lerobot::write(&recordings, &args.out, &options).map(|done| {
                json!({
                    "format": "lerobot",
                    "episodes": done.episodes,
                    "frames": done.frames,
                    "fps": done.fps,
                    "cameras": done.cameras,
                })
            })
        }
        ExportFormat::Mcap => mcap::write(&recordings, &args.out).map(|done| {
            json!({
                "format": "mcap",
                "episodes": done.episodes,
                "messages": done.messages,
                "cameras": done.cameras,
            })
        }),
    };
    match written {
        Ok(mut line) => {
            line["event"] = "exported".into();
            line["out"] = args.out.display().to_string().into();
            emit(line);
            ExitCode::SUCCESS
        }
        Err(error) => failed(&format!("the export failed: {error}")),
    }
}

#[cfg(not(feature = "export"))]
fn run_export(args: ExportArgs) -> ExitCode {
    let _ = (
        args.episodes,
        args.format,
        args.out,
        args.fps,
        args.robot_type,
    );
    failed(
        "this reactor-robot was built without export: \
         cargo build -p reactor-robot-ffi --release --features export",
    )
}

/// Prints one JSON object on its own line of stdout.
fn emit(line: Value) {
    println!("{line}");
}

fn run_replay(args: ReplayArgs) -> ExitCode {
    let recording = match Recording::load(&args.recording) {
        Ok(recording) => recording,
        Err(error) => return failed(&format!("{}: {error}", args.recording.display())),
    };
    // Every fault is checked against the recording before a session starts.
    let schedule = match replay::schedule(&recording, &args.faults) {
        Ok(schedule) => schedule,
        Err(error) => return failed(&error.to_string()),
    };
    let jwt = std::env::var(JWT_ENV).ok().filter(|t| !t.is_empty());
    if jwt.is_none() && !args.local {
        return failed(&format!(
            "a session on the coordinator needs a token in {JWT_ENV}, or use --local"
        ));
    }
    let config = RobotConfig::new(&args.api_url, &args.model)
        .with_local(args.local)
        .with_cameras(recording.cameras());
    let handle = match connect(config, jwt) {
        Ok(handle) => handle,
        Err((_, message)) => return failed(&format!("could not connect: {message}")),
    };
    let outcome = replay_on(&handle, &recording, &schedule, args.settle);
    handle.close();
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => failed(&message),
    }
}

fn failed(message: &str) -> ExitCode {
    eprintln!("reactor-robot: {message}");
    ExitCode::FAILURE
}

/// The statuses received so far, and the newest one.
#[derive(Default)]
struct Statuses {
    count: Mutex<(u64, Option<RobotStatus>)>,
    arrived: Condvar,
}

fn replay_on(
    handle: &ReactorRobot,
    recording: &Recording,
    schedule: &replay::Schedule,
    settle: Duration,
) -> Result<(), String> {
    let robot = handle.robot();
    emit(json!({
        "event": "connected",
        "session_id": robot.session_id(),
        "cameras": robot.cameras(),
    }));

    // The newest capture the robot took an item of, plus one; zero before
    // the first.
    let sent = Arc::new(AtomicUsize::new(0));
    let statuses = Arc::new(Statuses::default());
    let actions = Arc::new(AtomicU64::new(0));
    {
        let (sent, statuses) = (Arc::clone(&sent), Arc::clone(&statuses));
        robot.on_status(move |status| {
            let sent_capture = sent.load(Ordering::Relaxed).checked_sub(1);
            emit(json!({
                "event": "status",
                "sent_capture": sent_capture,
                "status": status_json(&status),
            }));
            let mut guard = statuses.count.lock().unwrap();
            guard.0 += 1;
            guard.1 = Some(status);
            statuses.arrived.notify_all();
        });
        let actions = Arc::clone(&actions);
        robot.on_actions(move |_| {
            actions.fetch_add(1, Ordering::Relaxed);
        });
    }

    let report = replay::play(recording, schedule, &robot.clock(), |scheduled, capture| {
        send_counted(&sent, scheduled, || robot.send(capture).map(drop))
    })
    .map_err(|error| format!("the replay stopped: {error}"))?;

    std::thread::sleep(settle);
    let final_status = ask_status(handle, &statuses);
    emit(json!({
        "event": "done",
        "report": report_json(&report),
        "actions": actions.load(Ordering::Relaxed),
        "status": final_status.as_ref().map(status_json),
    }));
    Ok(())
}

/// Sends `scheduled` through `send`, and once the robot took it, moves
/// `sent` up to its newest capture, plus one. A send the robot refused
/// leaves `sent` as it was.
fn send_counted(
    sent: &AtomicUsize,
    scheduled: &ScheduledSend,
    send: impl FnOnce() -> Result<(), SendError>,
) -> Result<(), SendError> {
    let result = send();
    if result.is_ok() {
        sent.fetch_max(scheduled.last_capture() + 1, Ordering::Relaxed);
    }
    result
}

/// Asks the model for a fresh `robot_status` when the robot may, and returns
/// the newest status received once it arrived, or once the wait ran out.
fn ask_status(handle: &ReactorRobot, statuses: &Statuses) -> Option<RobotStatus> {
    let robot = handle.robot();
    let before = statuses.count.lock().unwrap().0;
    if robot.commands().iter().any(|c| c == GET_ROBOT_STATUS) {
        if let Err(error) = block_on(robot.send_command(GET_ROBOT_STATUS, json!({}))) {
            log::warn!("could not ask for the final robot_status: {error}");
        }
        let guard = statuses.count.lock().unwrap();
        let (guard, _) = statuses
            .arrived
            .wait_timeout_while(guard, FINAL_STATUS_TIMEOUT, |(count, _)| *count <= before)
            .unwrap();
        return guard.1.clone();
    }
    statuses.count.lock().unwrap().1.clone()
}

fn report_json(report: &ReplayReport) -> Value {
    let injected = &report.injected;
    json!({
        "captures": report.captures,
        "sends": report.sends,
        "frames_sent": report.frames_sent,
        "states_sent": report.states_sent,
        "send_errors": report.send_errors,
        "max_lag_us": report.max_lag_us,
        "injected": {
            "dropped": injected.dropped,
            "delayed": injected.delayed,
            "shifted": injected.shifted,
            "lost": injected.lost,
            "held": injected.held,
        },
    })
}

/// A status as JSON, with the fields the model sent; the view stamps are
/// left out, as they say nothing of the replay.
fn status_json(status: &RobotStatus) -> Value {
    let mut out = Map::new();
    out.insert("runtime_time_us".into(), json!(status.runtime_time_us));
    out.insert("steps".into(), json!(status.steps));
    out.insert("connections".into(), json!(status.connections));
    out.insert("refusing".into(), json!(status.refusing));
    out.insert("sync".into(), json!(status.sync));
    out.insert("buffered".into(), json!(status.buffered));
    out.insert(
        "observe".into(),
        json!({
            "accepted": status.observe.accepted,
            "evicted": status.observe.evicted,
            "buffered": status.observe.buffered,
        }),
    );
    out.insert("unstamped".into(), json!(status.unstamped));
    out.insert("actions_failed".into(), json!(status.actions_failed));
    out.insert("executed_timeouts".into(), json!(status.executed_timeouts));
    out.insert("clock_offset_us".into(), json!(status.clock_offset_us));
    out.insert(
        "capture_to_action_p50_ms".into(),
        json!(status.capture_to_action_p50_ms),
    );
    out.insert(
        "capture_to_action_p95_ms".into(),
        json!(status.capture_to_action_p95_ms),
    );
    out.insert("policy_enabled".into(), json!(status.policy_enabled));
    for (key, value) in &status.extra {
        out.entry(key.clone()).or_insert_with(|| value.clone());
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<ReplayArgs>, String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        ReplayArgs::parse(&args)
    }

    #[test]
    fn the_replay_command_line_is_read_with_its_faults() {
        let args = parse(&[
            "rec",
            "--model",
            "robot-echo",
            "--local",
            "--api-url=http://localhost:8080",
            "--delay",
            "wrist=250@60..120",
            "--drop=scene=1@120",
            "--shift",
            "*=-20000@200",
            "--cut",
            "150:800",
            "--settle-ms",
            "500",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(args.recording, PathBuf::from("rec"));
        assert_eq!(args.model, "robot-echo");
        assert_eq!(args.api_url, "http://localhost:8080");
        assert!(args.local);
        assert_eq!(args.settle, Duration::from_millis(500));
        assert_eq!(
            args.faults,
            [
                Fault::delay("wrist=250@60..120").unwrap(),
                Fault::drop("scene=1@120").unwrap(),
                Fault::shift("*=-20000@200").unwrap(),
                Fault::cut("150:800").unwrap(),
            ]
        );
    }

    #[test]
    fn defaults_apply_and_help_is_no_error() {
        let args = parse(&["rec", "--model", "m"]).unwrap().unwrap();
        assert_eq!(args.api_url, DEFAULT_API_URL);
        assert!(!args.local);
        assert!(args.faults.is_empty());
        assert_eq!(args.settle, Duration::from_millis(DEFAULT_SETTLE_MS));
        assert!(parse(&["--help"]).unwrap().is_none());
    }

    fn parse_export(args: &[&str]) -> Result<Option<ExportArgs>, String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        ExportArgs::parse(&args)
    }

    #[test]
    fn the_export_command_line_is_read_with_its_episodes() {
        let args = parse_export(&[
            "ep1",
            "ep2",
            "--format=lerobot",
            "--out",
            "dataset",
            "--fps",
            "15",
            "--robot-type",
            "so100",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(args.episodes, [PathBuf::from("ep1"), PathBuf::from("ep2")]);
        assert_eq!(args.format, ExportFormat::LeRobot);
        assert_eq!(args.out, PathBuf::from("dataset"));
        assert_eq!(args.fps, Some(15));
        assert_eq!(args.robot_type.as_deref(), Some("so100"));
        let args = parse_export(&["ep", "--format", "mcap", "--out", "ep.mcap"])
            .unwrap()
            .unwrap();
        assert_eq!((args.format, args.fps), (ExportFormat::Mcap, None));
        assert!(parse_export(&["--help"]).unwrap().is_none());
        for bad in [
            &["--format", "mcap", "--out", "x"][..],
            &["ep", "--out", "x"],
            &["ep", "--format", "csv", "--out", "x"],
            &["ep", "--format", "mcap"],
            &["ep", "--format", "mcap", "--out", "x", "--fps", "0"],
            &["ep", "--format", "mcap", "--out", "x", "--bogus"],
        ] {
            assert!(parse_export(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_send_counts_its_newest_capture_once_the_robot_took_it() {
        use replay::{ScheduledFrame, ScheduledState};
        // Capture 90's delayed frame leaves with capture 102's state.
        let mixed = ScheduledSend {
            at_us: 0,
            frames: vec![ScheduledFrame {
                capture: 90,
                frame: 0,
                stamp_us: 0,
            }],
            state: Some(ScheduledState {
                capture: 102,
                stamp_us: 0,
            }),
        };
        let sent = AtomicUsize::new(0);
        assert!(send_counted(&sent, &mixed, || Err(SendError::NotConnected)).is_err());
        assert_eq!(
            sent.load(Ordering::Relaxed),
            0,
            "a refused send counts nothing"
        );
        send_counted(&sent, &mixed, || Ok(())).unwrap();
        assert_eq!(sent.load(Ordering::Relaxed), 103);
    }

    #[test]
    fn a_command_line_it_cannot_read_is_refused() {
        for bad in [
            &["--model", "m"][..],
            &["rec"],
            &["rec", "--model"],
            &["rec", "--model", "m", "--drop", "scene=0"],
            &["rec", "--model", "m", "--bogus"],
            &["rec", "other", "--model", "m"],
            &["rec", "--model", "m", "--settle-ms", "soon"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
