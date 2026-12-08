//! The robot's C ABI: a [`Robot`] connected to a policy model, the captures it
//! sends, and the actions it gets back.
//!
//! Every handle here is opaque. A [`ReactorRobotConnect`] comes from
//! [`reactor_robot_connect`]: the connect runs on its own, and is waited on
//! with [`reactor_robot_connect_wait`], cancelled with
//! [`reactor_robot_connect_cancel`], and released with
//! [`reactor_robot_connect_free`]. The [`ReactorRobot`] its wait hands out is
//! released with [`reactor_robot_destroy`]; a
//! [`ReactorCapture`] comes from [`reactor_robot_capture_begin`] and is either
//! sent with [`reactor_robot_send`], which consumes it, or released with
//! [`reactor_capture_free`].
//!
//! Every call that can fail returns a status, one of the `REACTOR_ROBOT_*`
//! codes, and when its `error_out` is not null stores a message there for the
//! caller to release with [`reactor_free_string`](crate::reactor_free_string).
//!
//! The actions callback runs on one thread of the SDK, never the caller's, in
//! the order the actions arrived and one call at a time. Its pointer and its
//! `user_data` stay callable until [`reactor_robot_destroy`] returns 0, and
//! are never called after: the same boundary [`reactor_destroy`](crate::reactor_destroy)
//! keeps, through the same [`CallbackGate`].
//!
//! A host that has the SDK run its loop gives a reader for each camera with
//! [`reactor_robot_camera`] and one for the state with
//! [`reactor_robot_state`], then starts the loop with [`reactor_robot_start`]
//! and stops it with [`reactor_robot_stop`]. The readers are callbacks too,
//! kept to the same boundary. The model's fields are set with
//! [`reactor_robot_set`], and named in the connect's configuration to be set
//! as it connects.
//!
//! A host that has the SDK play the chunks sets [`reactor_robot_execute`],
//! hears why the robot holds with [`reactor_robot_on_hold`], and follows the
//! robot's connection with [`reactor_robot_on_connection`]: a robot that
//! loses its session reconnects on its own, with a backoff, and joins, sets
//! its fields and publishes its cameras again. These callbacks are kept to
//! the same boundary as the actions callback.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt;
use reactor_core::events::ReactorEvent;
use reactor_core::http::StaticAuth;
use reactor_core::peer::PeerEvent;
use reactor_core::reactor::ReactorDeps;
use reactor_core::runtime::TokioPlatform;
use reactor_core::state::ReactorStatus;
use reactor_robot::{
    ActionRow, Actions, CameraFrame, CancelToken, Capture, CaptureError, Clock, ConnectionEvent,
    EpisodeError, EpisodeStart, EpisodeStep, FutureError, Hold, Image, Mode, PendingError,
    ReaderId, ReconnectConfig, ResultsError, Robot, RobotConfig, RobotError, RunError, RunHandle,
    RunStats, SendError, SetError, DEFAULT_ACTION_TIMEOUT_MS, DEFAULT_RECONNECT,
};

use crate::callbacks::{CallbackGate, Quiescence};
use crate::http::ReqwestHttpClient;
use crate::peer::{self, ReactorWebRtcPeerTransport};
use crate::{runtime, spawn_tracked, TaskSet};

/// The call succeeded.
pub const REACTOR_ROBOT_OK: c_int = 0;
/// An argument was refused: a null pointer, a string that is not UTF-8, JSON
/// that does not parse, a configuration with a missing or unknown key, or a
/// frame or state the capture refused.
pub const REACTOR_ROBOT_INVALID_ARGUMENT: c_int = 1;
/// The robot is not connected: its session is no longer ready.
pub const REACTOR_ROBOT_NOT_CONNECTED: c_int = 2;
/// A camera is not one the model declares, or not one the robot published.
pub const REACTOR_ROBOT_UNKNOWN_CAMERA: c_int = 3;
/// The core client failed: the session, the transport, a publish, or the data
/// channel refusing the state; or the model refused the client's role, or
/// answered its `join` with something the SDK cannot read.
pub const REACTOR_ROBOT_CORE_ERROR: c_int = 4;
/// A name an operator asked to watch is neither a camera of the model with a
/// view nor one of its outputs.
pub const REACTOR_ROBOT_UNKNOWN_TRACK: c_int = 5;
/// A wait ended at its timeout and the work goes on: wait again, or cancel it.
pub const REACTOR_ROBOT_PENDING: c_int = 6;
/// The work was cancelled before it finished.
pub const REACTOR_ROBOT_CANCELLED: c_int = 7;

/// A capture sent with [`reactor_robot_send_pending`] got its actions.
pub const REACTOR_PENDING_ACTIONS: c_int = 0;
/// The model answered a newer capture first, so this one gets no actions.
pub const REACTOR_PENDING_SKIPPED: c_int = 1;
/// The policy failed on the step that observed the capture; in stepped mode
/// also a step whose request or result failed, or whose result held no
/// actions, with no step number.
pub const REACTOR_PENDING_FAILED: c_int = 2;
/// The capture was answered in an episode other than the one running, and
/// its chunk was dropped.
pub const REACTOR_PENDING_OTHER_EPISODE: c_int = 3;
/// The robot disconnected, or lost its session, before the capture got an
/// answer.
pub const REACTOR_PENDING_DISCONNECTED: c_int = 4;

/// The pixel layout of a frame: three bytes per pixel, red, green, blue, rows
/// top to bottom with no padding.
pub const REACTOR_PIXEL_FORMAT_RGB8: u32 = 0;

/// A robot connected to a policy model.
pub struct ReactorRobot {
    robot: Arc<Robot>,
    /// Guards the actions callback. Retired by [`reactor_robot_destroy`].
    gate: Arc<CallbackGate>,
    /// The peer-event pump, the ICE flush, the heartbeat, the client-stats
    /// reporter and the clock-offset measurement, stopped by
    /// [`reactor_robot_destroy`].
    tasks: TaskSet,
    /// The media its transport decoded, read by [`reactor_robot_media_received`].
    media: Arc<MediaReceived>,
    /// Whether the newest run [`reactor_robot_start`] started has left its
    /// last tick, as [`reactor_robot_run_wait`] waits for.
    run_exit: Arc<RunExit>,
}

/// Whether the newest run started through the C ABI has ended: its loop
/// left its last tick, as opposed to only being asked to stop.
#[derive(Default)]
struct RunExit {
    /// The runs started so far, and whether the newest has ended.
    state: Mutex<(u64, bool)>,
    ended: Condvar,
}

impl RunExit {
    /// Follows `run`, started now, until its loop ends.
    fn follow(self: &Arc<Self>, run: RunHandle) {
        let generation = {
            let mut state = self.state.lock().unwrap();
            *state = (state.0 + 1, false);
            state.0
        };
        let exit = Arc::clone(self);
        thread::Builder::new()
            .name("reactor-robot-run-wait".into())
            .spawn(move || {
                // The only wait on the run: it returns once the loop's
                // thread, and with it its last tick, is done.
                run.wait();
                let mut state = exit.state.lock().unwrap();
                if state.0 == generation {
                    state.1 = true;
                    exit.ended.notify_all();
                }
            })
            .expect("spawn the thread that waits for a robot's run");
    }

    /// Whether a run was started here, and then whether it has ended.
    fn ended(&self) -> Option<bool> {
        let (runs, ended) = *self.state.lock().unwrap();
        (runs > 0).then_some(ended)
    }

    /// Waits until the newest run ended, for at most `timeout`; whether it
    /// did. True when none was started.
    fn wait(&self, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut state = self.state.lock().unwrap();
        while state.0 > 0 && !state.1 {
            match deadline {
                None => state = self.ended.wait(state).unwrap(),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    state = self.ended.wait_timeout(state, deadline - now).unwrap().0;
                }
            }
        }
        true
    }
}

/// The media a robot's transport decoded since it connected, frame by frame.
///
/// A robot resumes none of the model's outputs, so both counts stay at zero
/// unless something resumed one: they are how a host, or a test, checks that
/// the robot spends no bandwidth on media it never reads.
#[derive(Debug, Default)]
pub struct MediaReceived {
    video_frames: AtomicU64,
    audio_frames: AtomicU64,
}

impl MediaReceived {
    /// Counts one decoded video frame.
    pub fn video_frame(&self) {
        self.video_frames.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one decoded audio frame.
    pub fn audio_frame(&self) {
        self.audio_frames.fetch_add(1, Ordering::Relaxed);
    }

    /// The video and the audio frames counted so far.
    pub fn counts(&self) -> (u64, u64) {
        (
            self.video_frames.load(Ordering::Relaxed),
            self.audio_frames.load(Ordering::Relaxed),
        )
    }
}

/// One observation of the robot under one stamp, being filled.
pub struct ReactorCapture {
    capture: Capture,
}

/// The actions handed to the callback set with [`reactor_robot_on_actions`].
///
/// Borrowed for the duration of the callback: every pointer in it is invalid
/// once the callback returns, so copy what you keep.
#[repr(C)]
pub struct ReactorRobotActions {
    /// The step that computed them, counted from 0 in the session.
    pub step: u64,
    /// The stamp of the capture the step observed, as the robot sent it.
    pub capture_time_us: i64,
    /// `rows * columns` values, row after row.
    pub chunk: *const f64,
    /// Number of actions; at least one.
    pub rows: usize,
    /// Values in each action; at least one.
    pub columns: usize,
    /// Milliseconds between two consecutive rows; finite and above zero.
    pub dt_ms: f64,
    /// `columns` NUL-terminated column names, or null when the policy left them
    /// unnamed.
    pub names: *const *const c_char,
    /// Anything else the policy returned, as a JSON object; `{}` when nothing.
    pub extra_json: *const c_char,
    /// Milliseconds the policy took to compute the chunk.
    pub generate_ms: f64,
    /// Milliseconds from the runtime receiving the capture to sending the chunk.
    pub observation_age_ms: f64,
    /// The episode the step ran in, numbered from 1 in the session; 0 from a
    /// model that runs no episodes.
    pub episode_id: u64,
}

/// The callback actions are handed to.
pub type ReactorRobotOnActionsFn = unsafe extern "C" fn(*const ReactorRobotActions, *mut c_void);

/// What became of one capture sent with [`reactor_robot_send_pending`], as
/// its callback is handed it.
///
/// Borrowed for the duration of the callback: every pointer in it is invalid
/// once the callback returns, so copy what you keep.
#[repr(C)]
pub struct ReactorPendingOutcome {
    /// The stamp of the capture.
    pub capture_time_us: i64,
    /// One of `REACTOR_PENDING_*`.
    pub outcome: c_int,
    /// The capture's actions with `REACTOR_PENDING_ACTIONS`; null otherwise.
    pub actions: *const ReactorRobotActions,
    /// With `REACTOR_PENDING_SKIPPED`, the stamp of the newer capture the
    /// model answered; `capture_time_us` otherwise.
    pub answered_capture_time_us: i64,
    /// With `REACTOR_PENDING_FAILED`, the step whose policy failed; 0
    /// otherwise.
    pub step: u64,
    /// With `REACTOR_PENDING_OTHER_EPISODE`, the episode the chunk was
    /// computed in, 0 when it named none; 0 otherwise.
    pub episode_id: u64,
    /// Why there are no actions, for a person to read: with
    /// `REACTOR_PENDING_FAILED`, the error the policy raised; empty with
    /// `REACTOR_PENDING_ACTIONS`. Never null.
    pub message: *const c_char,
}

/// The callback a capture's outcome is handed to.
pub type ReactorRobotOnPendingFn = unsafe extern "C" fn(*const ReactorPendingOutcome, *mut c_void);

/// What [`reactor_robot_connect`] reads from its JSON.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ConnectConfig {
    api_url: String,
    model: String,
    #[serde(default)]
    jwt: Option<String>,
    #[serde(default)]
    local: bool,
    #[serde(default)]
    cameras: Vec<String>,
    #[serde(default)]
    mode: ConnectMode,
    #[serde(default)]
    readers: Vec<String>,
    #[serde(default)]
    set: serde_json::Map<String, serde_json::Value>,
    /// Missing: the default; null: never hold for `no_actions`.
    #[serde(default = "default_action_timeout_ms")]
    action_timeout_ms: Option<u64>,
    /// Missing or `true`: the default; `false`: never; an object: some of it
    /// overridden. Read into `reconnect_config` by [`ConnectConfig::parse`].
    #[serde(default)]
    reconnect: Option<serde_json::Value>,
    #[serde(skip)]
    reconnect_config: Option<ReconnectConfig>,
}

fn default_action_timeout_ms() -> Option<u64> {
    Some(DEFAULT_ACTION_TIMEOUT_MS)
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum ConnectMode {
    #[default]
    Streamed,
    Stepped,
}

/// The object form of the configuration's `reconnect`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReconnectJson {
    #[serde(default)]
    initial_ms: Option<u64>,
    #[serde(default)]
    max_ms: Option<u64>,
    #[serde(default)]
    max_attempts: Option<u32>,
}

/// How a robot reconnects, from the configuration's `reconnect`: missing or
/// `true` as [`DEFAULT_RECONNECT`], `false` never, or an object overriding
/// some of it.
fn reconnect_config(raw: Option<&serde_json::Value>) -> Result<Option<ReconnectConfig>, String> {
    match raw {
        None | Some(serde_json::Value::Bool(true)) => Ok(Some(DEFAULT_RECONNECT)),
        Some(serde_json::Value::Bool(false)) => Ok(None),
        Some(object @ serde_json::Value::Object(_)) => {
            let json: ReconnectJson = serde_json::from_value(object.clone())
                .map_err(|e| format!("robot config is not valid: reconnect: {e}"))?;
            Ok(Some(ReconnectConfig {
                initial_ms: json.initial_ms.unwrap_or(DEFAULT_RECONNECT.initial_ms),
                max_ms: json.max_ms.unwrap_or(DEFAULT_RECONNECT.max_ms),
                max_attempts: json.max_attempts,
            }))
        }
        Some(other) => Err(format!(
            "robot config is not valid: reconnect must be true, false or an object, not {other}"
        )),
    }
}

impl ConnectConfig {
    fn parse(raw: &str) -> Result<ConnectConfig, String> {
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|e| format!("robot config is not JSON: {e}"))?;
        if !value.is_object() {
            return Err("robot config must be a JSON object".into());
        }
        let mut config: ConnectConfig =
            serde_json::from_value(value).map_err(|e| format!("robot config is not valid: {e}"))?;
        config.reconnect_config = reconnect_config(config.reconnect.as_ref())?;
        if config.set.keys().any(String::is_empty) {
            return Err("robot config is not valid: a field to set needs a name".into());
        }
        if let Some(camera) = config.readers.iter().find(|c| c.is_empty()) {
            return Err(format!(
                "robot config is not valid: reader camera {camera:?} has no name"
            ));
        }
        Ok(config)
    }

    fn registration(&self) -> Registration {
        Registration {
            readers: self.readers.clone(),
            fields: self.set.clone().into_iter().collect(),
        }
    }

    fn robot_config(&self) -> RobotConfig {
        let mode = match self.mode {
            ConnectMode::Streamed => Mode::Streamed,
            ConnectMode::Stepped => Mode::Stepped,
        };
        RobotConfig::new(&self.api_url, &self.model)
            .with_local(self.local)
            .with_mode(mode)
            .with_cameras(self.cameras.iter().cloned())
            .with_action_timeout_ms(self.action_timeout_ms)
            .with_reconnect(self.reconnect_config)
    }
}

/// What a robot registers before it connects, from the connect's
/// configuration: the cameras the host gives a reader with
/// [`reactor_robot_camera`] once connected, checked against the model as it
/// connects, and the fields it sets as it connects.
#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct Registration {
    /// Cameras with a reader. Each reads nothing until the host gives its
    /// reader.
    pub readers: Vec<String>,
    /// The fields to set, in order.
    pub fields: Vec<(String, serde_json::Value)>,
}

impl Registration {
    fn apply(&self, robot: &Arc<Robot>) {
        for camera in &self.readers {
            robot.camera(camera, || None);
        }
        if !self.fields.is_empty() {
            // Recorded at once; not connected yet, the future has nothing to
            // send, and the connect sends the fields.
            drop(robot.set(self.fields.clone()));
        }
    }
}

/// A status and its message.
pub(crate) type Failure = (c_int, String);

/// Store `message` in `error_out` when the caller asked for it, and return
/// `status`.
pub(crate) unsafe fn fail(error_out: *mut *mut c_char, (status, message): Failure) -> c_int {
    if !error_out.is_null() {
        // A message with an interior NUL loses the rest rather than the whole.
        let message = message.split('\0').next().unwrap_or_default();
        *error_out = CString::new(message)
            .map(CString::into_raw)
            .unwrap_or(std::ptr::null_mut());
    }
    status
}

pub(crate) fn invalid(message: impl Into<String>) -> Failure {
    (REACTOR_ROBOT_INVALID_ARGUMENT, message.into())
}

/// A required NUL-terminated string, as UTF-8.
pub(crate) unsafe fn required_str<'a>(s: *const c_char, what: &str) -> Result<&'a str, Failure> {
    if s.is_null() {
        return Err(invalid(format!("{what} is null")));
    }
    CStr::from_ptr(s)
        .to_str()
        .map_err(|_| invalid(format!("{what} is not UTF-8")))
}

fn robot_failure(error: RobotError) -> Failure {
    let status = match error {
        RobotError::UnknownCamera { .. } | RobotError::CameraNotPublished { .. } => {
            REACTOR_ROBOT_UNKNOWN_CAMERA
        }
        RobotError::Core(_) | RobotError::Join(_) | RobotError::Set(_) => REACTOR_ROBOT_CORE_ERROR,
        RobotError::Future(FutureError::Cancelled) => REACTOR_ROBOT_CANCELLED,
        RobotError::Future(FutureError::TimedOut(_)) => REACTOR_ROBOT_PENDING,
        RobotError::Future(FutureError::Taken) => REACTOR_ROBOT_INVALID_ARGUMENT,
    };
    (status, error.to_string())
}

fn send_failure(error: SendError) -> Failure {
    let status = match error {
        SendError::NotConnected => REACTOR_ROBOT_NOT_CONNECTED,
        SendError::UnknownCamera { .. } => REACTOR_ROBOT_UNKNOWN_CAMERA,
        SendError::ObserveNotAllowed { .. } => REACTOR_ROBOT_INVALID_ARGUMENT,
        SendError::Core(_) => REACTOR_ROBOT_CORE_ERROR,
    };
    (status, error.to_string())
}

pub(crate) fn episode_failure(error: EpisodeError) -> Failure {
    use reactor_robot::CommandError;
    let status = match error {
        EpisodeError::Command(CommandError::NotConnected) | EpisodeError::Disconnected { .. } => {
            REACTOR_ROBOT_NOT_CONNECTED
        }
        EpisodeError::NotRunning { .. } => REACTOR_ROBOT_INVALID_ARGUMENT,
        _ => REACTOR_ROBOT_CORE_ERROR,
    };
    (status, error.to_string())
}

fn capture_failure(error: CaptureError) -> Failure {
    invalid(error.to_string())
}

fn set_failure(error: SetError) -> Failure {
    use reactor_robot::CommandError;
    let status = match error {
        SetError::EmptyName => REACTOR_ROBOT_INVALID_ARGUMENT,
        SetError::Command {
            source: CommandError::NotConnected,
            ..
        } => REACTOR_ROBOT_NOT_CONNECTED,
        SetError::Future(FutureError::Cancelled) => REACTOR_ROBOT_CANCELLED,
        SetError::Future(FutureError::TimedOut(_)) => REACTOR_ROBOT_PENDING,
        _ => REACTOR_ROBOT_CORE_ERROR,
    };
    (status, error.to_string())
}

fn run_failure(error: RunError) -> Failure {
    let status = match error {
        RunError::NotConnected => REACTOR_ROBOT_NOT_CONNECTED,
        RunError::UnknownCamera { .. } => REACTOR_ROBOT_UNKNOWN_CAMERA,
        _ => REACTOR_ROBOT_INVALID_ARGUMENT,
    };
    (status, error.to_string())
}

/// Connect a robot on `deps`, with `peer_events` the events of `deps.peer`.
///
/// The core of [`reactor_robot_connect`], with the transport left to the
/// caller, so a test can run it against a runtime played in-process.
#[doc(hidden)]
pub fn connect_with_deps(
    config: RobotConfig,
    deps: ReactorDeps,
    peer_events: UnboundedReceiver<PeerEvent>,
) -> Result<Box<ReactorRobot>, (c_int, String)> {
    connect_with_media(config, deps, peer_events, Arc::default())
}

/// [`connect_with_deps`], with `media` the counts the transport of `deps`
/// adds the frames it decodes to, for [`reactor_robot_media_received`] to
/// report.
///
/// Blocks until the robot connected, trying again as [`Robot::connect`]
/// does, or until that failed for good.
#[doc(hidden)]
pub fn connect_with_media(
    config: RobotConfig,
    deps: ReactorDeps,
    peer_events: UnboundedReceiver<PeerEvent>,
    media: Arc<MediaReceived>,
) -> Result<Box<ReactorRobot>, (c_int, String)> {
    let handle = prepare(config, &Registration::default(), deps, peer_events, media);
    let result = runtime().block_on(handle.robot.connect());
    finish_connect(handle, result)
}

/// A robot on `deps`, not connected yet, with the tasks that feed it its
/// transport's events.
fn prepare(
    config: RobotConfig,
    registration: &Registration,
    deps: ReactorDeps,
    mut peer_events: UnboundedReceiver<PeerEvent>,
    media: Arc<MediaReceived>,
) -> Box<ReactorRobot> {
    let robot = Arc::new(Robot::new(deps, config));
    registration.apply(&robot);
    let tasks: TaskSet = Arc::new(Mutex::new(Vec::new()));
    let reactor = robot.reactor().clone();
    spawn_tracked(&tasks, async move {
        while let Some(event) = peer_events.next().await {
            reactor.handle_peer_event(event).await;
        }
    });
    let reactor = robot.reactor().clone();
    spawn_tracked(&tasks, async move { reactor.run_ice_flush().await });
    // The robot's background work, such as ending an episode a dropped run
    // left running, runs with the handle's other tasks and stops with them.
    let spawned = Arc::clone(&tasks);
    robot.set_spawner(Arc::new(move |future| spawn_tracked(&spawned, future)));
    spawn_tracked(&tasks, robot.keep_connected());
    // Runs a stepped robot's steps; a streamed robot's ends at once.
    spawn_tracked(&tasks, robot.keep_stepping());
    // Each connection, the first and every reconnect, gets its own heartbeat
    // and stats reporter; each ends with its connection.
    let reactor = robot.reactor().clone();
    let mut events = reactor.subscribe();
    let per_connection = Arc::clone(&tasks);
    spawn_tracked(&tasks, async move {
        while let Some(event) = events.next().await {
            if matches!(event, ReactorEvent::StatusChanged(ReactorStatus::Ready)) {
                let heartbeat = Arc::clone(&reactor);
                spawn_tracked(
                    &per_connection,
                    async move { heartbeat.run_heartbeat().await },
                );
                let stats = Arc::clone(&reactor);
                spawn_tracked(
                    &per_connection,
                    async move { stats.run_client_stats().await },
                );
            }
        }
    });

    Box::new(ReactorRobot {
        robot,
        gate: Arc::new(CallbackGate::new()),
        tasks,
        media,
        run_exit: Arc::default(),
    })
}

/// The robot of `handle` once its connect ended with `result`: kept, with
/// the tasks that follow it, or with its tasks stopped.
fn finish_connect(
    handle: Box<ReactorRobot>,
    result: Result<(), RobotError>,
) -> Result<Box<ReactorRobot>, Failure> {
    match result {
        Ok(()) => {
            // Beside the connection, never in its way: it serves metrics only.
            // A reconnect measures again on its own.
            let robot = Arc::clone(&handle.robot);
            spawn_tracked(&handle.tasks, async move { robot.run_clock_offset().await });
            Ok(handle)
        }
        Err(error) => {
            // Connect already disconnected the robot; what is left is its tasks.
            stop_tasks(&handle.tasks);
            Err(robot_failure(error))
        }
    }
}

pub(crate) fn stop_tasks(tasks: &TaskSet) {
    for task in tasks.lock().unwrap().drain(..) {
        task.abort();
    }
}

/// Start connecting a robot to a policy model, and store the pending connect
/// in `*connect_out`, without waiting.
///
/// `config_json` is a JSON object: `api_url` and `model` (strings, required),
/// `jwt` (string or null; null for a local runtime), `local` (bool, default
/// false: talk to a local runtime's HTTP API), `cameras` (the camera tracks to
/// publish; empty, the default, publishes every video input of the model),
/// `mode` (`"streamed"`, the default: each capture goes out as it is sent,
/// its frames as video and its state as an `observe` message; or
/// `"stepped"`: each capture is one step request, one step in flight at a
/// time, and the newest capture waits for it in a slot of one), `readers` (the cameras
/// the host gives a reader with [`reactor_robot_camera`] once connected;
/// each must be a camera the robot publishes, or the connect fails with
/// `REACTOR_ROBOT_UNKNOWN_CAMERA`), `set` (an object of the model's
/// fields to set as the robot connects, each as its `set_<field>` command,
/// and again at every connect; one the model refuses fails the connect with
/// `REACTOR_ROBOT_CORE_ERROR`), `action_timeout_ms` (how long the robot
/// waits for its next chunk before it holds with `no_actions`; default 1000,
/// null never), and `reconnect` (`true`, the default: reconnect once the
/// session is lost, 250 ms before the first attempt, doubling up to 5 s, for
/// as long as it takes; `false`: never; or an object of `initial_ms`,
/// `max_ms` and `max_attempts` overriding some of that). An unknown key is
/// refused.
///
/// The connect runs on this library's threads: it starts a session, waits
/// until it is ready, joins it as `robot` and publishes the cameras, trying
/// again after each failure of the moment (the network, a session not ready
/// in time, a server error) until the session is ready. Wait on it with
/// [`reactor_robot_connect_wait`], which hands out the robot, stop it with
/// [`reactor_robot_connect_cancel`], and release it with
/// [`reactor_robot_connect_free`]. The robot resumes none of the model's
/// outputs, so it receives no media.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `config_json` or
/// `connect_out`, or a configuration that does not parse; nothing was
/// started, and `*connect_out` is untouched. Every other failure is the
/// wait's to report.
///
/// # Safety
///
/// `config_json` must be null or a NUL-terminated string. `connect_out` must
/// be null or writable. `error_out` must be null or writable. Must not be
/// called from a thread of this library's async runtime.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_connect(
    config_json: *const c_char,
    connect_out: *mut *mut ReactorRobotConnect,
    error_out: *mut *mut c_char,
) -> c_int {
    if connect_out.is_null() {
        return fail(error_out, invalid("connect_out is null"));
    }
    let config = match required_str(config_json, "config_json")
        .and_then(|raw| ConnectConfig::parse(raw).map_err(invalid))
    {
        Ok(config) => config,
        Err(failure) => return fail(error_out, failure),
    };
    let (deps, peer_events, media) = webrtc_deps(&config.robot_config(), config.jwt.clone());
    *connect_out = Box::into_raw(ReactorRobotConnect::start_registered(
        config.robot_config(),
        &config.registration(),
        deps,
        peer_events,
        media,
    ));
    REACTOR_ROBOT_OK
}

/// A robot's connect, running on this library's threads, from
/// [`reactor_robot_connect`].
pub struct ReactorRobotConnect {
    cancel: CancelToken,
    shared: Arc<ConnectShared>,
}

struct ConnectShared {
    outcome: Mutex<ConnectOutcome>,
    done: Condvar,
    /// Set by [`reactor_robot_connect_free`]: a robot that connects after it
    /// is closed at once, as nobody can take it.
    freed: AtomicBool,
}

enum ConnectOutcome {
    Pending,
    Connected(Box<ReactorRobot>),
    Failed(Failure),
    Taken,
}

impl ReactorRobotConnect {
    /// Starts connecting a robot on `deps`, with `peer_events` the events of
    /// `deps.peer`: the core of [`reactor_robot_connect`], with the
    /// transport left to the caller, so a test can run it against a runtime
    /// played in-process.
    #[doc(hidden)]
    pub fn start(
        config: RobotConfig,
        deps: ReactorDeps,
        peer_events: UnboundedReceiver<PeerEvent>,
        media: Arc<MediaReceived>,
    ) -> Box<ReactorRobotConnect> {
        Self::start_registered(config, &Registration::default(), deps, peer_events, media)
    }

    /// [`ReactorRobotConnect::start`] for a robot that registered
    /// `registration` before it connects.
    #[doc(hidden)]
    pub fn start_registered(
        config: RobotConfig,
        registration: &Registration,
        deps: ReactorDeps,
        peer_events: UnboundedReceiver<PeerEvent>,
        media: Arc<MediaReceived>,
    ) -> Box<ReactorRobotConnect> {
        let handle = prepare(config, registration, deps, peer_events, media);
        let future = handle.robot.connect();
        let cancel = future.cancel_token();
        let shared = Arc::new(ConnectShared {
            outcome: Mutex::new(ConnectOutcome::Pending),
            done: Condvar::new(),
            freed: AtomicBool::new(false),
        });
        let done = Arc::clone(&shared);
        runtime().spawn(async move {
            let result = future.await;
            let outcome = match finish_connect(handle, result) {
                Ok(handle) => ConnectOutcome::Connected(handle),
                Err(failure) => ConnectOutcome::Failed(failure),
            };
            // Decided under the lock free takes, so a robot is either handed
            // to a wait or closed here, never lost in between.
            let unclaimed = {
                let mut slot = done.outcome.lock().unwrap();
                if done.freed.load(Ordering::SeqCst) {
                    match outcome {
                        ConnectOutcome::Connected(handle) => Some(handle),
                        _ => None,
                    }
                } else {
                    *slot = outcome;
                    done.done.notify_all();
                    None
                }
            };
            if let Some(handle) = unclaimed {
                handle.close_async().await;
            }
        });
        Box::new(ReactorRobotConnect { cancel, shared })
    }

    /// Waits for the connect for at most `timeout` (`None`: for as long as it
    /// takes), and hands out its robot: [`reactor_robot_connect_wait`] for a
    /// Rust host. Must not be called from a thread of this library's async
    /// runtime.
    ///
    /// # Errors
    ///
    /// The status and message [`reactor_robot_connect_wait`] would return.
    pub fn wait(&self, timeout: Option<Duration>) -> Result<Box<ReactorRobot>, Failure> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut outcome = self.shared.outcome.lock().unwrap();
        while matches!(*outcome, ConnectOutcome::Pending) {
            match deadline {
                None => outcome = self.shared.done.wait(outcome).unwrap(),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err((REACTOR_ROBOT_PENDING, "the connect is still running".into()));
                    }
                    outcome = self
                        .shared
                        .done
                        .wait_timeout(outcome, deadline - now)
                        .unwrap()
                        .0;
                }
            }
        }
        match std::mem::replace(&mut *outcome, ConnectOutcome::Taken) {
            ConnectOutcome::Connected(robot) => Ok(robot),
            ConnectOutcome::Failed(failure) => {
                *outcome = ConnectOutcome::Failed(failure.clone());
                Err(failure)
            }
            ConnectOutcome::Taken => Err(invalid("the robot was already taken")),
            ConnectOutcome::Pending => unreachable!("waited above"),
        }
    }

    /// Cancels the connect: [`reactor_robot_connect_cancel`] for a Rust host.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

impl Drop for ReactorRobotConnect {
    fn drop(&mut self) {
        let outcome = {
            let mut slot = self.shared.outcome.lock().unwrap();
            self.shared.freed.store(true, Ordering::SeqCst);
            std::mem::replace(&mut *slot, ConnectOutcome::Taken)
        };
        self.cancel.cancel();
        if let ConnectOutcome::Connected(robot) = outcome {
            runtime().spawn(robot.close_async());
        }
    }
}

/// Wait for `connect` for at most `timeout_ms` milliseconds (negative: for as
/// long as it takes; 0: only look), and on success store its robot in
/// `*robot_out`, for the caller to release with [`reactor_robot_destroy`].
///
/// The robot is handed out once: a later wait returns
/// `REACTOR_ROBOT_INVALID_ARGUMENT`. A failure is returned again by every
/// later wait.
///
/// # Errors
///
/// `REACTOR_ROBOT_PENDING` when the connect is still running at the timeout;
/// it goes on. `REACTOR_ROBOT_CANCELLED` once it was cancelled.
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `connect` or `robot_out`, or a
/// robot already taken. `REACTOR_ROBOT_UNKNOWN_CAMERA` for a camera, to
/// publish or with a reader, the model does not declare as a video input, or
/// one with a reader the robot does not publish; the message names it and
/// the cameras it could be. `REACTOR_ROBOT_CORE_ERROR` when the session, the
/// transport, a publish, the robot's `join` or a field to set failed for good.
/// `*robot_out` is untouched on error.
///
/// # Safety
///
/// `connect` must be null or a live connect. `robot_out` and `error_out` must
/// be null or writable. Must not be called from a thread of this library's
/// async runtime, nor from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_connect_wait(
    connect: *mut ReactorRobotConnect,
    timeout_ms: i64,
    robot_out: *mut *mut ReactorRobot,
    error_out: *mut *mut c_char,
) -> c_int {
    let Some(connect) = connect.as_ref() else {
        return fail(error_out, invalid("connect is null"));
    };
    if robot_out.is_null() {
        return fail(error_out, invalid("robot_out is null"));
    }
    let timeout = u64::try_from(timeout_ms).ok().map(Duration::from_millis);
    match connect.wait(timeout) {
        Ok(robot) => {
            *robot_out = Box::into_raw(robot);
            REACTOR_ROBOT_OK
        }
        Err(failure) => fail(error_out, failure),
    }
}

/// Cancel `connect`: the attempt running stops where it stands, and what it
/// started is disconnected; its wait then returns `REACTOR_ROBOT_CANCELLED`.
/// A connect that already ended keeps its outcome. Null is accepted.
///
/// # Safety
///
/// `connect` must be null or a live connect.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_connect_cancel(connect: *mut ReactorRobotConnect) {
    if let Some(connect) = connect.as_ref() {
        connect.cancel();
    }
}

/// Release `connect`, cancelling it if it still runs. A robot it connected
/// and nobody took is disconnected and released. Null is accepted.
///
/// # Safety
///
/// `connect` must be null or a live connect, not waited on by another
/// thread, and must not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_connect_free(connect: *mut ReactorRobotConnect) {
    if !connect.is_null() {
        drop(Box::from_raw(connect));
    }
}

/// Connect a robot to a policy model over this library's WebRTC transport, and
/// wait until its cameras are published: [`reactor_robot_connect`] for a Rust
/// host, such as this library's command-line tools. `jwt` is `None` for a
/// local runtime.
///
/// Must not be called from a thread of this library's async runtime. Release
/// the robot with [`ReactorRobot::close`].
///
/// # Errors
///
/// The status and message [`reactor_robot_connect`] would return.
pub fn connect(
    config: RobotConfig,
    jwt: Option<String>,
) -> Result<Box<ReactorRobot>, (c_int, String)> {
    let (deps, peer_events, media) = webrtc_deps(&config, jwt);
    connect_with_media(config, deps, peer_events, media)
}

/// This library's WebRTC transport and HTTP client for a robot with
/// `config`, the events of its transport, and the media it counts.
fn webrtc_deps(
    config: &RobotConfig,
    jwt: Option<String>,
) -> (
    ReactorDeps,
    UnboundedReceiver<PeerEvent>,
    Arc<MediaReceived>,
) {
    let media = Arc::new(MediaReceived::default());
    let (video, audio) = (Arc::clone(&media), Arc::clone(&media));
    let (peer_tx, peer_rx) = futures::channel::mpsc::unbounded::<PeerEvent>();
    let peer = ReactorWebRtcPeerTransport::with_max_message_size(
        peer_tx,
        peer::default_adm_mode(),
        peer::DEFAULT_MAX_MESSAGE_SIZE,
    )
    .with_frame_callback(move |_, _, _, _, _, _, _| video.video_frame())
    .with_audio_callback(move |_, _, _, _| audio.audio_frame());
    let deps = ReactorDeps {
        http: Arc::new(ReqwestHttpClient::new(config.local)),
        auth: Arc::new(StaticAuth(jwt)),
        platform: Arc::new(TokioPlatform::new()),
        peer: Arc::new(peer),
    };
    (deps, peer_rx, media)
}

/// Runs `future` to completion on this library's async runtime, for a Rust
/// host awaiting a [`Robot`] call. Must not be called from a thread of that
/// runtime.
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    runtime().block_on(future)
}

impl ReactorRobot {
    /// The robot behind this handle.
    pub fn robot(&self) -> &Arc<Robot> {
        &self.robot
    }

    /// Disconnects the robot and stops its tasks: [`reactor_robot_destroy`]
    /// for a Rust host, which has no C callback to wait for.
    pub fn close(self) {
        runtime().block_on(self.close_async());
    }

    /// [`ReactorRobot::close`] from a task of this library's async runtime,
    /// for a robot nobody took from its connect.
    async fn close_async(self) {
        // The gate guards C callbacks only; a Rust host set none, and a robot
        // nobody took has none either.
        let _ = self.gate.retire();
        self.robot.disconnect().await;
        stop_tasks(&self.tasks);
    }
}

/// The id of the session `robot` is connected to, for an operator to join;
/// null when `robot` is null or its session has ended.
///
/// The string is heap-allocated and owned by the caller, who releases it with
/// [`reactor_free_string`](crate::reactor_free_string).
///
/// # Safety
///
/// `robot` must be null or a live robot.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_session_id(robot: *mut ReactorRobot) -> *mut c_char {
    robot
        .as_ref()
        .and_then(|robot| robot.robot.session_id())
        .and_then(|id| CString::new(id).ok())
        .map_or(std::ptr::null_mut(), CString::into_raw)
}

/// The media `robot` received since it connected: the video frames its
/// transport decoded in `*video_frames_out` and the audio frames in
/// `*audio_frames_out`, counted on every output.
///
/// A robot resumes none of the model's outputs, so both stay at zero unless
/// another client resumed one on the robot's connection.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or a null out pointer,
/// leaving both untouched.
///
/// # Safety
///
/// `robot` must be null or a live robot. Each out pointer must be null or
/// writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_media_received(
    robot: *mut ReactorRobot,
    video_frames_out: *mut u64,
    audio_frames_out: *mut u64,
) -> c_int {
    let Some(robot) = robot.as_ref() else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    if video_frames_out.is_null() || audio_frames_out.is_null() {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    }
    let (video, audio) = robot.media.counts();
    *video_frames_out = video;
    *audio_frames_out = audio;
    REACTOR_ROBOT_OK
}

/// Microseconds on the robot's clock: monotonic, never negative, shared by
/// every robot in the process. Every capture is stamped from it.
#[no_mangle]
pub extern "C" fn reactor_robot_clock_now_us() -> i64 {
    Clock::new().now_us()
}

/// Start a capture of `robot`, stamped now on its clock.
///
/// Returns null when `robot` is null. Release the capture by sending it with
/// [`reactor_robot_send`] or with [`reactor_capture_free`].
///
/// # Safety
///
/// `robot` must be null or a live robot.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_capture_begin(
    robot: *mut ReactorRobot,
) -> *mut ReactorCapture {
    let Some(robot) = robot.as_ref() else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(ReactorCapture {
        capture: robot.robot.capture(),
    }))
}

/// The stamp of `capture`, in microseconds on the robot's clock; -1 when
/// `capture` is null.
///
/// # Safety
///
/// `capture` must be null or a live capture.
#[no_mangle]
pub unsafe extern "C" fn reactor_capture_time_us(capture: *const ReactorCapture) -> i64 {
    capture
        .as_ref()
        .map_or(-1, |capture| capture.capture.capture_time_us())
}

/// Add the frame of camera `track` to `capture`.
///
/// `data` holds `len` bytes laid out as `format` says; only
/// `REACTOR_PIXEL_FORMAT_RGB8` for now, `width * height * 3` bytes. It is
/// copied once, so the buffer may be reused as soon as this returns. The frame
/// carries the capture's stamp, or `*capture_time_us` when that is not null:
/// a hardware stamp, already on the robot's clock.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null argument, an unknown format, an
/// empty image, a buffer of the wrong size, a negative stamp, or a second frame
/// for the same track. A refused frame leaves the capture as it was.
///
/// # Safety
///
/// `capture` must be null or a live capture, not used from another thread
/// during the call. `track` must be null or a NUL-terminated string. `data`
/// must be null or readable for `len` bytes. `capture_time_us` must be null or
/// readable. `error_out` must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_capture_frame(
    capture: *mut ReactorCapture,
    track: *const c_char,
    format: u32,
    width: u32,
    height: u32,
    data: *const u8,
    len: usize,
    capture_time_us: *const i64,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let capture = capture.as_mut().ok_or_else(|| invalid("capture is null"))?;
        let track = required_str(track, "track")?;
        if data.is_null() {
            return Err(invalid(format!("frame for track {track:?} has no data")));
        }
        if format != REACTOR_PIXEL_FORMAT_RGB8 {
            return Err(invalid(format!(
                "frame for track {track:?} has unknown pixel format {format}"
            )));
        }
        let image = Image::rgb8(width, height, std::slice::from_raw_parts(data, len));
        match capture_time_us.as_ref() {
            None => capture.capture.frame(track, image),
            Some(&stamp) => capture.capture.frame_at(track, image, stamp),
        }
        .map_err(capture_failure)
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Set the robot's state for `capture`, a JSON object, replacing any set
/// before. It carries the capture's stamp.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null argument, JSON that does not
/// parse, or JSON that is not an object. A refused state leaves the capture as
/// it was.
///
/// # Safety
///
/// As [`reactor_capture_frame`]; `state_json` must be null or a NUL-terminated
/// string.
#[no_mangle]
pub unsafe extern "C" fn reactor_capture_state_json(
    capture: *mut ReactorCapture,
    state_json: *const c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let capture = capture.as_mut().ok_or_else(|| invalid("capture is null"))?;
        let raw = required_str(state_json, "state_json")?;
        let state: serde_json::Value = serde_json::from_str(raw)
            .map_err(|e| invalid(format!("robot state is not JSON: {e}")))?;
        capture.capture.state(state).map_err(capture_failure)
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Release a capture that will not be sent. Null is accepted.
///
/// # Safety
///
/// `capture` must be null or a live capture, and must not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_capture_free(capture: *mut ReactorCapture) {
    if !capture.is_null() {
        drop(Box::from_raw(capture));
    }
}

/// Send `capture` to the model, without waiting. Consumes `capture`, whether
/// the send succeeds or not.
///
/// Each frame is queued for its camera's encoder under its stamp; a camera
/// holds at most two frames waiting, and a frame sent to a full queue drops
/// the oldest one. The state goes on the data channel under the capture's
/// stamp. Never blocks on an encoder.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `capture`.
/// `REACTOR_ROBOT_NOT_CONNECTED` once the session is no longer ready, and
/// `REACTOR_ROBOT_UNKNOWN_CAMERA` for a frame of a camera the robot did not
/// publish; either way nothing was sent. `REACTOR_ROBOT_CORE_ERROR` when the
/// data channel refused the state; the frames were queued all the same.
///
/// # Safety
///
/// `robot` must be null or a live robot. `capture` must be null or a live
/// capture, and must not be used again. `error_out` must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_send(
    robot: *mut ReactorRobot,
    capture: *mut ReactorCapture,
    error_out: *mut *mut c_char,
) -> c_int {
    let capture = (!capture.is_null()).then(|| Box::from_raw(capture));
    let Some(robot) = robot.as_ref() else {
        return fail(error_out, invalid("robot is null"));
    };
    let Some(capture) = capture else {
        return fail(error_out, invalid("capture is null"));
    };
    // The capture's pending actions are let go, which stops their wait:
    // reactor_robot_send_pending is the send that keeps it.
    match robot.robot.send(capture.capture) {
        Ok(_) => REACTOR_ROBOT_OK,
        Err(error) => fail(error_out, send_failure(error)),
    }
}

/// Send `capture` to the model as [`reactor_robot_send`] does, and hand what
/// becomes of it to `on_done`, once. Consumes `capture`, whether the send
/// succeeds or not.
///
/// `on_done` gets the capture's actions, the first whose stamp is the
/// capture's, or why it gets none: a newer capture was answered first, the
/// policy failed on its step, its chunk belonged to another episode, or the
/// robot disconnected. These are the outcomes of the Rust SDK's
/// `PendingActions`, for the same reasons. The actions reach the callback
/// set with [`reactor_robot_on_actions`] all the same. A null `on_done` sends
/// as [`reactor_robot_send`] does.
///
/// `on_done` runs on a thread of the SDK, never the caller's, and may call
/// back into this library. It is not called when the send fails, nor once
/// [`reactor_robot_destroy`] began: a host that keeps a wait for each
/// capture ends those still open itself after destroying the robot. Every
/// `on_done` passed, and its `user_data`, stays callable until
/// [`reactor_robot_destroy`] returns 0.
///
/// # Errors
///
/// As [`reactor_robot_send`].
///
/// # Safety
///
/// As [`reactor_robot_send`]. `user_data` must be safe to use from the SDK's
/// threads.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_send_pending(
    robot: *mut ReactorRobot,
    capture: *mut ReactorCapture,
    on_done: Option<ReactorRobotOnPendingFn>,
    user_data: *mut c_void,
    error_out: *mut *mut c_char,
) -> c_int {
    let capture = (!capture.is_null()).then(|| Box::from_raw(capture));
    let Some(robot) = robot.as_ref() else {
        return fail(error_out, invalid("robot is null"));
    };
    let Some(capture) = capture else {
        return fail(error_out, invalid("capture is null"));
    };
    let pending = match robot.robot.send(capture.capture) {
        Ok(pending) => pending,
        Err(error) => return fail(error_out, send_failure(error)),
    };
    let Some(on_done) = on_done else {
        return REACTOR_ROBOT_OK;
    };
    let gate = Arc::clone(&robot.gate);
    // As an integer, so the task is Send; the caller vouched for the thread.
    let user_data = user_data as usize;
    runtime().spawn(async move {
        let capture_time_us = pending.capture_time_us();
        let outcome = pending.await;
        // On a blocking thread: the callback may call back into this library,
        // which blocks on the runtime.
        runtime().spawn_blocking(move || {
            let Some(_admitted) = gate.enter() else {
                return;
            };
            call_pending(on_done, user_data, capture_time_us, outcome);
        });
    });
    REACTOR_ROBOT_OK
}

/// Hands `outcome`, the outcome of the capture stamped `capture_time_us`, to
/// `on_done`.
unsafe fn call_pending(
    on_done: ReactorRobotOnPendingFn,
    user_data: usize,
    capture_time_us: i64,
    outcome: Result<Actions, PendingError>,
) {
    let mut raw = ReactorPendingOutcome {
        capture_time_us,
        outcome: REACTOR_PENDING_ACTIONS,
        actions: std::ptr::null(),
        answered_capture_time_us: capture_time_us,
        step: 0,
        episode_id: 0,
        message: std::ptr::null(),
    };
    let message = match &outcome {
        Ok(_) => String::new(),
        Err(PendingError::Failed(failed)) => failed.reason.clone(),
        Err(error) => error.to_string(),
    };
    let message = CString::new(message).unwrap_or_default();
    raw.message = message.as_ptr();
    match outcome {
        Ok(actions) => {
            let view = ActionsView::new(&actions);
            let actions_raw = view.raw(&actions);
            raw.actions = &actions_raw;
            on_done(&raw, user_data as *mut c_void);
        }
        Err(error) => {
            match error {
                PendingError::Skipped {
                    answered_capture_time_us,
                    ..
                } => {
                    raw.outcome = REACTOR_PENDING_SKIPPED;
                    raw.answered_capture_time_us = answered_capture_time_us;
                }
                PendingError::Failed(failed) => {
                    raw.outcome = REACTOR_PENDING_FAILED;
                    raw.step = failed.step;
                }
                // A stepped step that failed as a request: no step number,
                // the reason in the message.
                PendingError::NoActions { .. }
                | PendingError::InvalidResponse { .. }
                | PendingError::RequestFailed { .. } => {
                    raw.outcome = REACTOR_PENDING_FAILED;
                }
                PendingError::OtherEpisode { episode_id, .. } => {
                    raw.outcome = REACTOR_PENDING_OTHER_EPISODE;
                    raw.episode_id = episode_id.unwrap_or(0);
                }
                // Nothing cancels or times out this wait: the robot is
                // gone, the one other way it can end.
                PendingError::Disconnected | PendingError::Future(_) => {
                    raw.outcome = REACTOR_PENDING_DISCONNECTED;
                }
            }
            on_done(&raw, user_data as *mut c_void);
        }
    }
}

/// What [`reactor_robot_start_episode`] reads from its JSON.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartConfig {
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    seed: Option<i64>,
    #[serde(default)]
    metadata: Option<serde_json::Map<String, serde_json::Value>>,
}

impl StartConfig {
    pub(crate) fn parse(raw: &str) -> Result<EpisodeStart, String> {
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|e| format!("episode start is not JSON: {e}"))?;
        if !value.is_object() {
            return Err("episode start must be a JSON object".into());
        }
        let config: StartConfig = serde_json::from_value(value)
            .map_err(|e| format!("episode start is not valid: {e}"))?;
        Ok(EpisodeStart {
            task: config.task,
            seed: config.seed,
            metadata: config.metadata,
        })
    }
}

/// Start an episode of `robot`, and store its id in `*episode_id_out`.
///
/// `start_json` is null, for an episode with nothing asked of it, or a JSON
/// object: `task` (string), `seed` (integer) and `metadata` (object), each
/// optional. An unknown key is refused. Blocks until the model announced the
/// episode. From then on until it ends, the actions callback gets only chunks
/// computed in it: one of an earlier episode still on its way is dropped.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `episode_id_out`,
/// or a `start_json` that does not parse. `REACTOR_ROBOT_NOT_CONNECTED`
/// before the robot joined its session. `REACTOR_ROBOT_CORE_ERROR` when the
/// robot's role may not start episodes, the model refused it (an episode
/// already runs, or a field it cannot take), or it announced no episode.
/// `*episode_id_out` is untouched on error.
///
/// # Safety
///
/// `robot` must be null or a live robot. `start_json` must be null or a
/// NUL-terminated string. `episode_id_out` and `error_out` must be null or
/// writable. Must not be called from a thread of this library's async
/// runtime, nor from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_start_episode(
    robot: *mut ReactorRobot,
    start_json: *const c_char,
    episode_id_out: *mut u64,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        if episode_id_out.is_null() {
            return Err(invalid("episode_id_out is null"));
        }
        let start = if start_json.is_null() {
            EpisodeStart::default()
        } else {
            StartConfig::parse(required_str(start_json, "start_json")?).map_err(invalid)?
        };
        let episode = runtime()
            .block_on(robot.robot.start_episode(&start))
            .map_err(episode_failure)?;
        *episode_id_out = episode.id;
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// End episode `episode_id` of `robot`, as aborted when `aborted` is not 0,
/// if it still runs.
///
/// Stores 1 in `*ended_out` when this call ended it, and 0 when it no longer
/// ran: it already ended by the model's step limit, another client or a
/// reset. Nothing is sent then, so an episode another client started since is
/// never ended in its place. Blocks until the model announced the end; once
/// this returns, the actions callback gets no chunk of the episode.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `ended_out`.
/// `REACTOR_ROBOT_NOT_CONNECTED` before the robot joined its session.
/// `REACTOR_ROBOT_CORE_ERROR` when the robot's role may not end episodes,
/// the model refused it, or it announced no end. `*ended_out` is untouched
/// on error.
///
/// # Safety
///
/// As [`reactor_robot_start_episode`]; `ended_out` must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_end_episode(
    robot: *mut ReactorRobot,
    episode_id: u64,
    aborted: c_int,
    ended_out: *mut c_int,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        if ended_out.is_null() {
            return Err(invalid("ended_out is null"));
        }
        let ended = runtime()
            .block_on(robot.robot.end_episode(episode_id, aborted != 0))
            .map_err(episode_failure)?;
        *ended_out = c_int::from(ended.is_some());
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// An episode of a robot to run until it ends, from
/// [`reactor_robot_episode_run`].
///
/// It holds the robot on its own, so waiting on it with
/// [`reactor_episode_run_wait`] needs no lock on the [`ReactorRobot`] handle:
/// the host goes on sending captures from another thread meanwhile, and a
/// [`reactor_robot_destroy`] ends the wait.
pub struct ReactorEpisodeRun {
    robot: Arc<Robot>,
    episode_id: u64,
    max_steps: Option<u64>,
}

/// What [`reactor_episode_run_wait`] reports of an episode, as JSON.
#[derive(serde::Serialize)]
struct EpisodeSummaryJson<'a> {
    episode_id: u64,
    result: &'a str,
    steps: u64,
    duration_ms: f64,
    reached_max_steps: bool,
}

/// Prepare to run episode `episode_id` of `robot` until it ends, for at most
/// `max_steps` steps when it is 0 or more, or with no limit of the robot's
/// own when it is negative. Nothing is sent until
/// [`reactor_episode_run_wait`].
///
/// Returns null when `robot` is null. Release the run with
/// [`reactor_episode_run_free`]; it may outlive the robot.
///
/// # Safety
///
/// `robot` must be null or a live robot.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_episode_run(
    robot: *mut ReactorRobot,
    episode_id: u64,
    max_steps: i64,
) -> *mut ReactorEpisodeRun {
    let Some(robot) = robot.as_ref() else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(ReactorEpisodeRun {
        robot: Arc::clone(&robot.robot),
        episode_id,
        max_steps: u64::try_from(max_steps).ok(),
    }))
}

/// Run the episode of `run` until it ends, and store how it turned out in
/// `*result_json_out`, a JSON object the caller releases with
/// [`reactor_free_string`](crate::reactor_free_string): `episode_id`,
/// `result` (as the model announced it), `steps` (as the model counted
/// them), `duration_ms` and `reached_max_steps`.
///
/// The episode ends by the model, another client, or the robot: once the
/// actions callback returned from the episode's `max_steps`-th chunk, the
/// robot ends it with `end_episode`, not as aborted. Captures the host sends
/// meanwhile are what make the policy step. An episode that already ended,
/// if it is the newest that did, returns at once.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `run` or `result_json_out`,
/// or an episode that neither runs nor is the newest that ended.
/// `REACTOR_ROBOT_NOT_CONNECTED` when the robot is not connected or loses its
/// session first, as [`reactor_robot_destroy`] makes it.
/// `REACTOR_ROBOT_CORE_ERROR` when ending it at `max_steps` failed.
/// `*result_json_out` is untouched on error.
///
/// # Safety
///
/// `run` must be null or a live run, not waited on by another thread.
/// `result_json_out` and `error_out` must be null or writable. Must not be
/// called from a thread of this library's async runtime, nor from inside a
/// callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_episode_run_wait(
    run: *mut ReactorEpisodeRun,
    result_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let run = run.as_ref().ok_or_else(|| invalid("run is null"))?;
        if result_json_out.is_null() {
            return Err(invalid("result_json_out is null"));
        }
        let result = runtime()
            .block_on(run.robot.run_episode(run.episode_id, run.max_steps))
            .map_err(episode_failure)?;
        let json = serde_json::to_string(&EpisodeSummaryJson {
            episode_id: result.episode.id,
            result: &result.result,
            steps: result.steps,
            duration_ms: result.duration_ms,
            reached_max_steps: result.reached_max_steps,
        })
        .expect("an episode result serializes");
        *result_json_out = CString::new(json).expect("JSON has no NUL").into_raw();
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Release a run. Null is accepted.
///
/// # Safety
///
/// `run` must be null or a live run, not in use on another thread, and must
/// not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_episode_run_free(run: *mut ReactorEpisodeRun) {
    if !run.is_null() {
        drop(Box::from_raw(run));
    }
}

fn results_failure(error: ResultsError) -> Failure {
    let status = match error {
        ResultsError::NoSession => REACTOR_ROBOT_NOT_CONNECTED,
        ResultsError::NotEmpty { .. } => REACTOR_ROBOT_INVALID_ARGUMENT,
        _ => REACTOR_ROBOT_CORE_ERROR,
    };
    (status, error.to_string())
}

/// A step as [`reactor_robot_episode_steps`] reports it: its `step.json`,
/// with the files it kept.
fn episode_step_json(step: &EpisodeStep) -> serde_json::Value {
    let mut value = step.record.raw.clone();
    let files: Vec<serde_json::Value> = step
        .files
        .iter()
        .map(
            |f| serde_json::json!({"name": f.name, "content_type": f.content_type, "size": f.size}),
        )
        .collect();
    if let Some(object) = value.as_object_mut() {
        object.insert("number".into(), step.number.into());
        object.insert("files".into(), files.into());
    }
    value
}

/// Store in `*steps_json_out` the steps of episode `episode_id` the model
/// still keeps, read from the step results of the newest session `robot`
/// connected to: a JSON array, in order, of each step's `step.json` with its
/// `number` in the step results (its folder, counted from 1) and a `files`
/// array of the files it kept (`name`, `content_type`, `size`). The
/// caller releases it with [`reactor_free_string`](crate::reactor_free_string).
///
/// The model keeps each step for 300 s; a step that kept no `step.json`, as
/// one whose `generate()` raised, is left out. Blocks on HTTP requests.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `steps_json_out`.
/// `REACTOR_ROBOT_NOT_CONNECTED` when the robot never connected.
/// `REACTOR_ROBOT_CORE_ERROR` when the session has no step results, a
/// request failed, or a file is malformed. `*steps_json_out` is untouched on
/// error.
///
/// # Safety
///
/// `robot` must be null or a live robot. `steps_json_out` and `error_out`
/// must be null or writable. Must not be called from a thread of this
/// library's async runtime, nor from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_episode_steps(
    robot: *mut ReactorRobot,
    episode_id: u64,
    steps_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        if steps_json_out.is_null() {
            return Err(invalid("steps_json_out is null"));
        }
        let steps = runtime()
            .block_on(robot.robot.episode_steps(episode_id))
            .map_err(results_failure)?;
        let json: Vec<serde_json::Value> = steps.iter().map(episode_step_json).collect();
        let json = serde_json::Value::from(json).to_string();
        *steps_json_out = CString::new(json).expect("JSON has no NUL").into_raw();
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Copy every file the steps of episode `episode_id` kept into the directory
/// `dir`, which must not exist or be empty, and store what was recorded in
/// `*recording_json_out`, a JSON object the caller releases with
/// [`reactor_free_string`](crate::reactor_free_string): `path`,
/// `session_id`, `episode` (its `episode.json`, with how it ended when the
/// robot heard it end), `cameras` and `steps` (their numbers in the step
/// results, which name their folders, in order).
///
/// The directory outlives the model's step results, kept 300 s, and
/// `reactor-robot export` turns it into a dataset. Blocks on HTTP requests.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`, `dir` or
/// `recording_json_out`, or a `dir` that holds anything.
/// `REACTOR_ROBOT_NOT_CONNECTED` when the robot never connected.
/// `REACTOR_ROBOT_CORE_ERROR` when the episode has no step left, a request
/// failed, a file is malformed, or writing failed; `dir` may then hold part
/// of the recording. `*recording_json_out` is untouched on error.
///
/// # Safety
///
/// As [`reactor_robot_episode_steps`]; `dir` must be null or a
/// NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_episode_record(
    robot: *mut ReactorRobot,
    episode_id: u64,
    dir: *const c_char,
    recording_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        let dir = std::path::PathBuf::from(required_str(dir, "dir")?);
        if recording_json_out.is_null() {
            return Err(invalid("recording_json_out is null"));
        }
        let recording = runtime()
            .block_on(robot.robot.record_episode(episode_id, &dir))
            .map_err(results_failure)?;
        let json = serde_json::json!({
            "path": recording.dir.display().to_string(),
            "session_id": recording.session_id,
            "episode": recording.episode.to_json(),
            "cameras": recording.cameras,
            "steps": recording.steps.iter().map(|s| s.number).collect::<Vec<_>>(),
        })
        .to_string();
        *recording_json_out = CString::new(json).expect("JSON has no NUL").into_raw();
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// The C view of `actions`, with the storage its pointers point into.
pub(crate) struct ActionsView {
    names: Option<(Vec<CString>, Vec<*const c_char>)>,
    extra: CString,
}

impl ActionsView {
    pub(crate) fn new(actions: &Actions) -> ActionsView {
        let names = actions.names.as_ref().map(|names| {
            let owned: Vec<CString> = names
                .iter()
                // The parser refuses a name holding a NUL, so every name converts.
                .map(|n| CString::new(n.as_str()).unwrap_or_default())
                .collect();
            let pointers = owned.iter().map(|n| n.as_ptr()).collect();
            (owned, pointers)
        });
        let extra = serde_json::Value::Object(actions.extra.clone()).to_string();
        ActionsView {
            names,
            extra: CString::new(extra).unwrap_or_default(),
        }
    }

    pub(crate) fn raw(&self, actions: &Actions) -> ReactorRobotActions {
        ReactorRobotActions {
            step: actions.step,
            capture_time_us: actions.capture_time_us,
            chunk: actions.chunk.as_slice().as_ptr(),
            rows: actions.chunk.rows(),
            columns: actions.chunk.columns(),
            dt_ms: actions.dt_ms,
            names: self
                .names
                .as_ref()
                .map_or(std::ptr::null(), |(_, pointers)| pointers.as_ptr()),
            extra_json: self.extra.as_ptr(),
            generate_ms: actions.generate_ms,
            observation_age_ms: actions.observation_age_ms,
            episode_id: actions.episode_id.unwrap_or(0),
        }
    }
}

/// Set the callback that receives the policy's actions, replacing the one set
/// before; null stops delivery. Returns `REACTOR_ROBOT_INVALID_ARGUMENT` for
/// a null `robot`.
///
/// The callback runs on one thread of the SDK, never the caller's, once per
/// `actions` message, in the order they arrived; one call ends before the next
/// begins, so a slow callback delays the ones after it. Actions that arrive
/// while no callback is set are dropped. The callback may send captures and
/// set another callback.
///
/// Every callback set, and its `user_data`, stays callable until
/// [`reactor_robot_destroy`] returns 0.
///
/// # Safety
///
/// `robot` must be null or a live robot. `user_data` must be safe to use from
/// the SDK's thread.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_on_actions(
    robot: *mut ReactorRobot,
    callback: Option<ReactorRobotOnActionsFn>,
    user_data: *mut c_void,
) -> c_int {
    let Some(robot) = robot.as_ref() else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    let gate = Arc::clone(&robot.gate);
    // As an integer, so the closure is Send; the caller vouched for the thread.
    let user_data = user_data as usize;
    robot.robot.on_actions(move |actions| {
        let Some(callback) = callback else {
            return;
        };
        let view = ActionsView::new(&actions);
        let raw = view.raw(&actions);
        let Some(_admitted) = gate.enter() else {
            return;
        };
        callback(&raw, user_data as *mut c_void);
    });
    REACTOR_ROBOT_OK
}

/// One row of a chunk, handed to the callback set with
/// [`reactor_robot_execute`] when it is due.
///
/// Borrowed for the duration of the callback: `values` is invalid once the
/// callback returns, so copy what you keep.
#[repr(C)]
pub struct ReactorRobotActionRow {
    /// The step of the chunk, counted from 0 in the session.
    pub step: u64,
    /// The row's index in its chunk, from 0.
    pub index: usize,
    /// How many rows the chunk has.
    pub rows: usize,
    /// The row's `columns` values.
    pub values: *const f64,
    /// Values in the row; at least one.
    pub columns: usize,
    /// When the row is due, in microseconds on the robot's clock: the chunk's
    /// `capture_time_us` plus `index * dt_ms`.
    pub due_us: i64,
    /// The stamp of the capture the chunk's step observed.
    pub capture_time_us: i64,
    /// Milliseconds between two consecutive rows.
    pub dt_ms: f64,
    /// The episode the step ran in, from 1 in the session; 0 from a model
    /// that runs no episodes.
    pub episode_id: u64,
}

/// The callback each row is handed to.
pub type ReactorRobotExecuteFn = unsafe extern "C" fn(*const ReactorRobotActionRow, *mut c_void);

/// A hold, as it started, handed to the callback set with
/// [`reactor_robot_on_hold`].
///
/// Borrowed for the duration of the callback: copy the strings you keep.
#[repr(C)]
pub struct ReactorRobotHold {
    /// Why: `no_actions`, `actions_failed`, `disconnected`, `episode_ended`
    /// or `policy_disabled`.
    pub reason: *const c_char,
    /// When it started, in microseconds on the robot's clock.
    pub since_us: i64,
    /// The step of the newest chunk handed on in the connection before the
    /// hold, or -1 when none was.
    pub last_step: i64,
    /// What the reason came with, for a person to read, or null.
    pub detail: *const c_char,
}

/// The callback each hold is handed to.
pub type ReactorRobotOnHoldFn = unsafe extern "C" fn(*const ReactorRobotHold, *mut c_void);

/// A step of the robot's connection, handed to the callback set with
/// [`reactor_robot_on_connection`].
///
/// Borrowed for the duration of the callback: copy the strings you keep.
#[repr(C)]
pub struct ReactorRobotConnectionEvent {
    /// Where the connection stands: `connected`, `disconnected`,
    /// `reconnecting`, `reconnected` or `failed`.
    pub state: *const c_char,
    /// The reconnect attempt, from 1 since the connection was lost; 0 for
    /// `connected` and `disconnected`.
    pub attempt: u32,
    /// The session the robot is connected to, or lost; null when none.
    pub session_id: *const c_char,
    /// For a person to read, or null.
    pub detail: *const c_char,
}

/// The callback each step of the connection is handed to.
pub type ReactorRobotOnConnectionFn =
    unsafe extern "C" fn(*const ReactorRobotConnectionEvent, *mut c_void);

/// `text` as a C string, with any NUL dropped.
fn c_string(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

/// Set the callback that plays the policy's actions, one row at a time,
/// each when it is due on the robot's clock, replacing the one set before.
///
/// Row `i` of a chunk is due at the chunk's `capture_time_us` plus
/// `i * dt_ms`. A row whose time passed before it could play is skipped; a
/// chunk of a later step replaces the rows not yet played of the one before;
/// a chunk of a step that is not after the newest is ignored. The callback
/// runs on one thread of the SDK, never the caller's nor the one the actions
/// callback runs on, one row at a time, in order: it should hand the row to
/// the robot and return. It plays the same chunks the actions callback
/// receives, each before that callback runs. Once every row of a chunk was
/// reached, the robot reports to the model how many played, with
/// `executed {step, rows}`, when its role may send it. The rows still queued
/// are dropped when the connection is lost.
///
/// Every callback set, and its `user_data`, stays callable until
/// [`reactor_robot_destroy`] returns 0.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `callback`.
///
/// # Safety
///
/// `robot` must be null or a live robot. `user_data` must be safe to use from
/// the SDK's thread.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_execute(
    robot: *mut ReactorRobot,
    callback: Option<ReactorRobotExecuteFn>,
    user_data: *mut c_void,
) -> c_int {
    let (Some(robot), Some(callback)) = (robot.as_ref(), callback) else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    let gate = Arc::clone(&robot.gate);
    let user_data = UserData(user_data as usize);
    robot.robot.execute(move |row: ActionRow| {
        let values = row.values();
        let raw = ReactorRobotActionRow {
            step: row.step(),
            index: row.index,
            rows: row.actions.chunk.rows(),
            values: values.as_ptr(),
            columns: values.len(),
            due_us: row.due_us,
            capture_time_us: row.actions.capture_time_us,
            dt_ms: row.actions.dt_ms,
            episode_id: row.actions.episode_id.unwrap_or(0),
        };
        let Some(_admitted) = gate.enter() else {
            return;
        };
        // SAFETY: the host vouched for the callback and its user_data until
        // destroy, which the gate keeps.
        unsafe { callback(&raw, user_data.0 as *mut c_void) };
    });
    REACTOR_ROBOT_OK
}

/// Set the callback that hears of each time the robot holds, replacing the
/// one set before; null stops delivery.
///
/// A hold starts when the robot is left without fresh actions: no chunk
/// within `action_timeout_ms`, a step the policy failed, the session no
/// longer ready, the running episode's end, or an operator turning the
/// policy off. The callback is called once per hold, with the reason it
/// started for; the hold ends at the next chunk. It runs on one thread of the
/// SDK, never the caller's nor the one the actions callback runs on, one call
/// at a time; it should bring the robot to rest and return.
///
/// Every callback set, and its `user_data`, stays callable until
/// [`reactor_robot_destroy`] returns 0.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`.
///
/// # Safety
///
/// `robot` must be null or a live robot. `user_data` must be safe to use from
/// the SDK's thread.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_on_hold(
    robot: *mut ReactorRobot,
    callback: Option<ReactorRobotOnHoldFn>,
    user_data: *mut c_void,
) -> c_int {
    let Some(robot) = robot.as_ref() else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    let gate = Arc::clone(&robot.gate);
    let user_data = UserData(user_data as usize);
    robot.robot.on_hold(move |hold: Hold| {
        let Some(callback) = callback else {
            return;
        };
        let reason = c_string(hold.reason.as_str());
        let detail = hold.detail.as_deref().map(c_string);
        let raw = ReactorRobotHold {
            reason: reason.as_ptr(),
            since_us: hold.since_us,
            last_step: hold
                .last_step
                .and_then(|s| i64::try_from(s).ok())
                .unwrap_or(-1),
            detail: detail.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
        };
        let Some(_admitted) = gate.enter() else {
            return;
        };
        // SAFETY: as for the row callback.
        unsafe { callback(&raw, user_data.0 as *mut c_void) };
    });
    REACTOR_ROBOT_OK
}

/// Set the callback that hears of each step of the robot's connection,
/// replacing the one set before; null stops delivery.
///
/// A robot whose session stops being ready while it is connected holds with
/// `disconnected`, and reconnects as its configuration's `reconnect` says:
/// it resumes the same session, or starts a new one when the runtime no
/// longer keeps it, and joins, sets its fields and publishes its cameras
/// again. The frames it had queued are dropped, so the first frame each
/// camera sends on the new connection is a keyframe of a fresh capture. The
/// callback hears `disconnected`, then `reconnecting` before each attempt,
/// and `reconnected` once back, or `failed` when the robot gave up and is
/// disconnected. It runs on one thread of the SDK, never the caller's nor the
/// one the actions callback runs on, one call at a time, in order. The first
/// connect's `connected` is told as the robot is handed out, so a callback
/// set after may not hear it.
///
/// Every callback set, and its `user_data`, stays callable until
/// [`reactor_robot_destroy`] returns 0.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`.
///
/// # Safety
///
/// `robot` must be null or a live robot. `user_data` must be safe to use from
/// the SDK's thread.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_on_connection(
    robot: *mut ReactorRobot,
    callback: Option<ReactorRobotOnConnectionFn>,
    user_data: *mut c_void,
) -> c_int {
    let Some(robot) = robot.as_ref() else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    let gate = Arc::clone(&robot.gate);
    let user_data = UserData(user_data as usize);
    robot.robot.on_connection(move |event: ConnectionEvent| {
        let Some(callback) = callback else {
            return;
        };
        let state = c_string(event.state.as_str());
        let session_id = event.session_id.as_deref().map(c_string);
        let detail = event.detail.as_deref().map(c_string);
        let raw = ReactorRobotConnectionEvent {
            state: state.as_ptr(),
            attempt: event.attempt,
            session_id: session_id.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            detail: detail.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
        };
        let Some(_admitted) = gate.enter() else {
            return;
        };
        // SAFETY: as for the row callback.
        unsafe { callback(&raw, user_data.0 as *mut c_void) };
    });
    REACTOR_ROBOT_OK
}

/// A camera frame a reader hands back, filled by the reader set with
/// [`reactor_robot_camera`].
///
/// `data` stays the reader's own: the SDK copies it as soon as the reader
/// returns, and the reader must keep it readable until then.
#[repr(C)]
pub struct ReactorRobotFrame {
    /// The pixel layout of `data`; only `REACTOR_PIXEL_FORMAT_RGB8` for now.
    pub format: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The pixels: `width * height * 3` bytes in RGB8.
    pub data: *const u8,
    /// Bytes at `data`.
    pub len: usize,
}

/// A camera's reader: fills `*frame_out` with the camera's newest frame and
/// returns 1, returns 0 when it has none this tick, or a negative value when
/// the read failed.
pub type ReactorRobotReadFrameFn =
    unsafe extern "C" fn(frame_out: *mut ReactorRobotFrame, user_data: *mut c_void) -> c_int;

/// The state's reader: stores the robot's state, a NUL-terminated JSON
/// object it keeps readable until it returns, in `*state_json_out` and
/// returns 1, returns 0 when it has none this tick, or a negative value when
/// the read failed.
pub type ReactorRobotReadStateFn =
    unsafe extern "C" fn(state_json_out: *mut *const c_char, user_data: *mut c_void) -> c_int;

/// A host's `user_data`, as an integer, so a reader is `Send`; the host
/// vouched for the thread.
#[derive(Clone, Copy)]
struct UserData(usize);

/// Reads one frame from `callback`, copying it, while `gate` admits.
unsafe fn read_frame(
    gate: &CallbackGate,
    callback: ReactorRobotReadFrameFn,
    user_data: UserData,
) -> Result<Option<CameraFrame>, String> {
    let Some(_admitted) = gate.enter() else {
        return Ok(None);
    };
    let mut frame = ReactorRobotFrame {
        format: REACTOR_PIXEL_FORMAT_RGB8,
        width: 0,
        height: 0,
        data: std::ptr::null(),
        len: 0,
    };
    let status = callback(&mut frame, user_data.0 as *mut c_void);
    match status {
        0 => return Ok(None),
        1 => {}
        status if status < 0 => return Err(format!("the reader returned {status}")),
        status => return Err(format!("the reader returned {status}, not 1, 0 or below")),
    }
    if frame.format != REACTOR_PIXEL_FORMAT_RGB8 {
        return Err(format!(
            "the reader's frame has unknown pixel format {}",
            frame.format
        ));
    }
    if frame.data.is_null() {
        return Err("the reader's frame has no data".into());
    }
    let data = std::slice::from_raw_parts(frame.data, frame.len).to_vec();
    Ok(Some(CameraFrame::rgb8(frame.width, frame.height, data)))
}

/// Reads the state from `callback`, parsing it, while `gate` admits.
unsafe fn read_state(
    gate: &CallbackGate,
    callback: ReactorRobotReadStateFn,
    user_data: UserData,
) -> Result<Option<serde_json::Value>, String> {
    let Some(_admitted) = gate.enter() else {
        return Ok(None);
    };
    let mut json: *const c_char = std::ptr::null();
    let status = callback(&mut json, user_data.0 as *mut c_void);
    match status {
        0 => return Ok(None),
        1 => {}
        status if status < 0 => return Err(format!("the reader returned {status}")),
        status => return Err(format!("the reader returned {status}, not 1, 0 or below")),
    }
    if json.is_null() {
        return Err("the reader returned no state".into());
    }
    let raw = CStr::from_ptr(json)
        .to_str()
        .map_err(|_| "the reader's state is not UTF-8".to_string())?;
    serde_json::from_str(raw)
        .map(Some)
        .map_err(|e| format!("the reader's state is not JSON: {e}"))
}

/// Read camera `name` with `callback` at each tick of
/// [`reactor_robot_start`], replacing the reader it had.
///
/// The reader runs on a thread of the SDK of its own, never the caller's,
/// one read at a time, and must return within half a period or its frame is
/// left out of that tick. The frame it hands back is copied as soon as it
/// returns. A frame the capture refuses (empty, or a buffer of the wrong
/// size) is logged and left out; a read that returns a negative value is
/// counted as failed. A run already started keeps the readers it started
/// with.
///
/// Every reader set, and its `user_data`, stays callable until
/// [`reactor_robot_destroy`] returns 0, as the actions callback does.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`, `name` or
/// `callback`. A camera the robot does not publish is refused by
/// [`reactor_robot_start`].
///
/// # Safety
///
/// `robot` must be null or a live robot. `name` must be null or a
/// NUL-terminated string. `user_data` must be safe to use from the SDK's
/// threads. `error_out` must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_camera(
    robot: *mut ReactorRobot,
    name: *const c_char,
    callback: Option<ReactorRobotReadFrameFn>,
    user_data: *mut c_void,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        let name = required_str(name, "name")?;
        let callback = callback.ok_or_else(|| invalid("callback is null"))?;
        let gate = Arc::clone(&robot.gate);
        let user_data = UserData(user_data as usize);
        robot.robot.try_camera(name, move || {
            // SAFETY: the host vouched for the callback and its user_data
            // until destroy, which the gate keeps.
            unsafe { read_frame(&gate, callback, user_data) }
        });
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Read the robot's state with `callback` at each tick of
/// [`reactor_robot_start`], replacing the reader it had.
///
/// Runs as a camera's reader does ([`reactor_robot_camera`]); the JSON it
/// hands back is parsed as soon as it returns, and must be an object.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `callback`.
///
/// # Safety
///
/// As [`reactor_robot_camera`].
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_state(
    robot: *mut ReactorRobot,
    callback: Option<ReactorRobotReadStateFn>,
    user_data: *mut c_void,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        let callback = callback.ok_or_else(|| invalid("callback is null"))?;
        let gate = Arc::clone(&robot.gate);
        let user_data = UserData(user_data as usize);
        robot.robot.try_state(move || {
            // SAFETY: as in reactor_robot_camera.
            unsafe { read_state(&gate, callback, user_data) }
        });
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Set fields of the model, `fields_json` a JSON object of each field and its
/// value: each goes as its `set_<field>` command, with `{<field>: value}`.
///
/// The fields are recorded, each replacing the value it had, and sent again
/// at every connect. They are sent now, in order, and this blocks until the
/// model took them.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`, JSON that does not
/// parse or is not an object, or a field with no name; nothing is recorded.
/// `REACTOR_ROBOT_NOT_CONNECTED` once the robot is no longer connected.
/// `REACTOR_ROBOT_CORE_ERROR` for a field the robot's role may not set, as
/// one the model does not have, or that the model refused; the fields after
/// it are not sent, and all stay recorded.
///
/// # Safety
///
/// `robot` must be null or a live robot. `fields_json` must be null or a
/// NUL-terminated string. `error_out` must be null or writable. Must not be
/// called from a thread of this library's async runtime, nor from inside a
/// callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set(
    robot: *mut ReactorRobot,
    fields_json: *const c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        let fields = parse_fields(fields_json)?;
        runtime()
            .block_on(robot.robot.set(fields))
            .map_err(set_failure)
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// The fields a set reads from `fields_json`: a JSON object.
unsafe fn parse_fields(
    fields_json: *const c_char,
) -> Result<serde_json::Map<String, serde_json::Value>, Failure> {
    let raw = required_str(fields_json, "fields_json")?;
    let fields: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| invalid(format!("fields are not JSON: {e}")))?;
    match fields {
        serde_json::Value::Object(fields) => Ok(fields),
        _ => Err(invalid("fields must be a JSON object")),
    }
}

/// Start the robot's loop on a thread of the SDK, and return at once.
///
/// At `hz` ticks a second, or at the rate the model's session states when
/// `hz` is 0, each tick stamps one capture, reads every camera and the state
/// into it in parallel with the readers set with [`reactor_robot_camera`] and
/// [`reactor_robot_state`], each within half a period, and sends it as
/// [`reactor_robot_send`] does. The ticks never drift: a late one never
/// pushes the next, and those the loop fell a whole period behind on are
/// skipped. The actions reach the callback set with
/// [`reactor_robot_on_actions`].
///
/// The run lasts until [`reactor_robot_stop`] or [`reactor_robot_destroy`];
/// [`reactor_robot_run_stats`] tells whether it still runs, and
/// [`reactor_robot_run_wait`] waits until it ended.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`, an `hz` below zero or
/// not a number, an `hz` of 0 for a model that states no rate, no reader at
/// all, or a run already running. `REACTOR_ROBOT_NOT_CONNECTED` once the
/// robot is no longer connected. `REACTOR_ROBOT_UNKNOWN_CAMERA` for a reader
/// of a camera the robot did not publish.
///
/// # Safety
///
/// `robot` must be null or a live robot. `error_out` must be null or
/// writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_start(
    robot: *mut ReactorRobot,
    hz: f64,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        let hz = (hz != 0.0).then_some(hz);
        let run = robot.robot.start(hz).map_err(run_failure)?;
        robot.run_exit.follow(run);
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Stop the robot's loop, if it runs, without waiting: no tick fires after
/// the one in flight. Stopping a loop that is not running does nothing.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`.
///
/// # Safety
///
/// `robot` must be null or a live robot.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_stop(robot: *mut ReactorRobot) -> c_int {
    let Some(robot) = robot.as_ref() else {
        return REACTOR_ROBOT_INVALID_ARGUMENT;
    };
    robot.robot.stop();
    REACTOR_ROBOT_OK
}

/// What a run did, as [`reactor_robot_run_stats`] reports it.
fn run_stats_json(stats: &RunStats, running: bool) -> serde_json::Value {
    let readers: Vec<serde_json::Value> = stats
        .readers
        .iter()
        .map(|r| {
            let (kind, name) = match &r.reader {
                ReaderId::Camera(camera) => ("camera", Some(camera.as_str())),
                ReaderId::State => ("state", None),
            };
            serde_json::json!({
                "kind": kind, "name": name, "read": r.read, "empty": r.empty,
                "late": r.late, "busy": r.busy, "failed": r.failed,
            })
        })
        .collect();
    serde_json::json!({
        "running": running,
        "hz": stats.hz,
        "ticks": stats.ticks,
        "missed_ticks": stats.missed_ticks,
        "sent": stats.sent,
        "send_errors": stats.send_errors,
        "empty_ticks": stats.empty_ticks,
        "readers": readers,
    })
}

/// Store what the robot's newest loop did in `*stats_json_out`, a JSON
/// object the caller releases with
/// [`reactor_free_string`](crate::reactor_free_string), or the JSON `null`
/// before the robot ever ran: `running` (whether its loop has yet to leave
/// its last tick: a run asked to stop runs until it has), `hz`,
/// `ticks`, `missed_ticks` (skipped as the loop fell behind), `sent`,
/// `send_errors`, `empty_ticks` (nothing to send), and `readers`, cameras
/// first, then the state, each with `kind` (`"camera"` or `"state"`), `name`
/// (the camera, or null), `read`, `empty`, `late` (not back within half a
/// period), `busy` (still reading when a tick fired) and `failed`.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `stats_json_out`;
/// `*stats_json_out` is then untouched.
///
/// # Safety
///
/// `robot` must be null or a live robot. `stats_json_out` and `error_out`
/// must be null or writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_run_stats(
    robot: *mut ReactorRobot,
    stats_json_out: *mut *mut c_char,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        if stats_json_out.is_null() {
            return Err(invalid("stats_json_out is null"));
        }
        let json = match robot.robot.last_run() {
            // Running until the loop left its last tick, not only until it
            // was asked to stop: its counters are final only then.
            Some(run) => {
                let ended = robot.run_exit.ended().unwrap_or_else(|| run.stopped());
                run_stats_json(&run.stats(), !ended)
            }
            None => serde_json::Value::Null,
        };
        *stats_json_out = CString::new(json.to_string())
            .expect("JSON has no NUL")
            .into_raw();
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Wait until the robot's newest run ended, for at most `timeout_ms`
/// milliseconds (negative: for as long as it takes; 0: only look): until its
/// loop left its last tick, which [`reactor_robot_stop`] does not wait for.
/// Its statistics are final from then on. A robot that never ran has
/// nothing to wait for.
///
/// # Errors
///
/// `REACTOR_ROBOT_PENDING` when the run still runs at the timeout.
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot`.
///
/// # Safety
///
/// `robot` must be null or a live robot. `error_out` must be null or
/// writable. Must not be called from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_run_wait(
    robot: *mut ReactorRobot,
    timeout_ms: i64,
    error_out: *mut *mut c_char,
) -> c_int {
    let Some(robot) = robot.as_ref() else {
        return fail(error_out, invalid("robot is null"));
    };
    let timeout = u64::try_from(timeout_ms).ok().map(Duration::from_millis);
    if robot.run_exit.wait(timeout) {
        REACTOR_ROBOT_OK
    } else {
        fail(
            error_out,
            (REACTOR_ROBOT_PENDING, "the run is still running".into()),
        )
    }
}

/// A set of the model's fields on its way, begun with
/// [`reactor_robot_set_begin`]: to wait for, cancel and release.
pub struct ReactorRobotSet {
    cancel: CancelToken,
    shared: Arc<SetShared>,
}

struct SetShared {
    outcome: Mutex<Option<Result<(), Failure>>>,
    done: Condvar,
}

/// Begin setting fields of the model, as [`reactor_robot_set`] does, and
/// return at once with the set on its way in `*set_out`, to wait for with
/// [`reactor_robot_set_wait`], cancel with [`reactor_robot_set_cancel`], and
/// release with [`reactor_robot_set_free`].
///
/// The fields are recorded, and the set takes its turn, before this
/// returns: sets reach the model in the order they were begun, after the
/// fields a connect sends.
///
/// # Errors
///
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `robot` or `set_out`, or
/// JSON that is not an object; nothing is recorded and `*set_out` is
/// untouched. Every other failure is the set's own, returned by
/// [`reactor_robot_set_wait`].
///
/// # Safety
///
/// `robot` must be null or a live robot. `fields_json` must be null or a
/// NUL-terminated string. `set_out` and `error_out` must be null or
/// writable.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set_begin(
    robot: *mut ReactorRobot,
    fields_json: *const c_char,
    set_out: *mut *mut ReactorRobotSet,
    error_out: *mut *mut c_char,
) -> c_int {
    let result = (|| {
        let robot = robot.as_ref().ok_or_else(|| invalid("robot is null"))?;
        if set_out.is_null() {
            return Err(invalid("set_out is null"));
        }
        let fields = parse_fields(fields_json)?;
        let future = robot.robot.set(fields);
        let cancel = future.cancel_token();
        let shared = Arc::new(SetShared {
            outcome: Mutex::new(None),
            done: Condvar::new(),
        });
        let done = Arc::clone(&shared);
        runtime().spawn(async move {
            let outcome = future.await.map_err(set_failure);
            *done.outcome.lock().unwrap() = Some(outcome);
            done.done.notify_all();
        });
        *set_out = Box::into_raw(Box::new(ReactorRobotSet { cancel, shared }));
        Ok(())
    })();
    match result {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure),
    }
}

/// Wait for `set` for at most `timeout_ms` milliseconds (negative: for as
/// long as it takes; 0: only look). Every later wait returns the same.
///
/// # Errors
///
/// `REACTOR_ROBOT_PENDING` when the set is still on its way at the timeout;
/// it goes on. `REACTOR_ROBOT_CANCELLED` once it was cancelled.
/// `REACTOR_ROBOT_INVALID_ARGUMENT` for a null `set`. Otherwise as
/// [`reactor_robot_set`].
///
/// # Safety
///
/// `set` must be null or a live set. `error_out` must be null or writable.
/// Must not be called from a thread of this library's async runtime, nor
/// from inside a callback of this library.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set_wait(
    set: *mut ReactorRobotSet,
    timeout_ms: i64,
    error_out: *mut *mut c_char,
) -> c_int {
    let Some(set) = set.as_ref() else {
        return fail(error_out, invalid("set is null"));
    };
    let deadline = u64::try_from(timeout_ms)
        .ok()
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let mut outcome = set.shared.outcome.lock().unwrap();
    while outcome.is_none() {
        match deadline {
            None => outcome = set.shared.done.wait(outcome).unwrap(),
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return fail(
                        error_out,
                        (REACTOR_ROBOT_PENDING, "the set is still on its way".into()),
                    );
                }
                outcome = set
                    .shared
                    .done
                    .wait_timeout(outcome, deadline - now)
                    .unwrap()
                    .0;
            }
        }
    }
    match outcome.as_ref().expect("waited above") {
        Ok(()) => REACTOR_ROBOT_OK,
        Err(failure) => fail(error_out, failure.clone()),
    }
}

/// Cancel `set`: it stops waiting for the model at once, and sends none of
/// its fields after the one on its way, which is not rolled back; its wait
/// then returns `REACTOR_ROBOT_CANCELLED`. The fields stay recorded for the
/// next connect. A set that already ended keeps its outcome. Null is
/// accepted.
///
/// # Safety
///
/// `set` must be null or a live set.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set_cancel(set: *mut ReactorRobotSet) {
    if let Some(set) = set.as_ref() {
        set.cancel.cancel();
    }
}

/// Release `set`, cancelling it if it is still on its way. Null is accepted.
///
/// # Safety
///
/// `set` must be null or a live set, not waited on by another thread, and
/// must not be used again.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_set_free(set: *mut ReactorRobotSet) {
    if !set.is_null() {
        let set = Box::from_raw(set);
        set.cancel.cancel();
    }
}

/// Disconnect and release a robot, and with it the right to call back into
/// the host.
///
/// Its loop, if one runs, stops first. Returns 0 when no callback, the actions
/// callback or a reader, is running and none will start: only then may
/// the host release what its callback pointers refer to. Returns -1 when a
/// callback is still running and could not be waited for, because the host is
/// wedged inside it or because this was called from inside it; the robot is
/// still released, but the callback pointers must be kept alive. Null is
/// accepted and returns 0.
///
/// Blocks while a callback in flight returns, then while the session ends.
///
/// # Safety
///
/// `robot` must be null or a live robot, must not be in use on another thread,
/// and must not be used again. Captures begun from it remain valid and must
/// still be freed.
#[no_mangle]
pub unsafe extern "C" fn reactor_robot_destroy(robot: *mut ReactorRobot) -> c_int {
    if robot.is_null() {
        return 0;
    }
    let robot = Box::from_raw(robot);
    // The gate first: after this no callback starts, and those running are done
    // or given up on.
    let quiescence = robot.gate.retire();
    runtime().block_on(robot.robot.disconnect());
    stop_tasks(&robot.tasks);
    drop(robot);
    match quiescence {
        Quiescence::Complete => 0,
        Quiescence::Incomplete => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connect_json_reads_stepped_and_defaults_to_streamed() {
        for (raw, expected) in [
            (
                r#"{"api_url":"http://localhost","model":"m","mode":"stepped"}"#,
                Mode::Stepped,
            ),
            (
                r#"{"api_url":"http://localhost","model":"m","mode":"streamed"}"#,
                Mode::Streamed,
            ),
            (
                r#"{"api_url":"http://localhost","model":"m"}"#,
                Mode::Streamed,
            ),
        ] {
            let config = ConnectConfig::parse(raw).unwrap();
            assert_eq!(config.robot_config().mode, expected, "{raw}");
        }
    }
}
